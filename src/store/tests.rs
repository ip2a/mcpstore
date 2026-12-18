use super::*;
use base64::Engine;
use serde_json::Map;
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use crate::config::{McpStoreExtension, ScopeDeclarations, ScopeDescriptor};
use crate::identity::{InstanceId, ScopeRef, ServiceInstanceKey};

fn temp_config_path() -> String {
    std::env::temp_dir()
        .join(format!("mcpstore-store-{}.json", uuid::Uuid::new_v4()))
        .to_string_lossy()
        .to_string()
}

fn store_scope() -> ScopeRef {
    ScopeRef::Store
}

fn agent_scope(agent_id: &str) -> ScopeRef {
    ScopeRef::Agent {
        agent_id: agent_id.to_string(),
    }
}

fn instance_id(service_name: &str, scope: ScopeRef) -> InstanceId {
    ServiceInstanceKey::new(service_name, scope).instance_id()
}

fn store_instance_id(service_name: &str) -> InstanceId {
    instance_id(service_name, store_scope())
}

async fn wait_for_definition(store: &MCPStore, name: &str) {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if store
            .kernel
            .control
            .registry
            .find_definition(name)
            .await
            .is_some()
        {
            return;
        }
        if Instant::now() > deadline {
            panic!("timed out waiting for definition {name}");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn wait_for_instance(store: &MCPStore, instance_id: InstanceId, present: bool) {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if store.find_instance(instance_id).await.is_some() == present {
            return;
        }
        if Instant::now() > deadline {
            panic!("timed out waiting for instance {instance_id} present={present}");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn write_temp_file(contents: &str) -> String {
    let path = std::env::temp_dir().join(format!("mcpstore-file-{}.txt", uuid::Uuid::new_v4()));
    std::fs::write(&path, contents).unwrap();
    path.to_string_lossy().to_string()
}

fn stdio_config() -> ServerConfig {
    ServerConfig {
        url: None,
        command: Some("echo".to_string()),
        args: vec!["fixture".to_string()],
        env: HashMap::new(),
        headers: HashMap::new(),
        auth: Default::default(),
        auth_method: Default::default(),
        transport: Some("stdio".to_string()),
        working_dir: None,
        description: Some("fixture".to_string()),
        mcpstore: None,
        extra: Map::new(),
    }
}

fn oauth_http_config() -> ServerConfig {
    let mut config = stdio_config();
    config.command = None;
    config.args.clear();
    config.url = Some("https://mcp.example/protected".to_string());
    config.transport = Some("streamable-http".to_string());
    config.auth = serde_json::from_value(serde_json::json!({
        "type": "oauth_authorization_code",
        "client_id": "client-1",
        "redirect_uri": "http://127.0.0.1:8787/oauth/callback",
        "scopes": ["tools.read"]
    }))
    .unwrap();
    config
}

fn broken_stdio_config() -> ServerConfig {
    ServerConfig {
        url: None,
        command: Some("__mcpstore_missing_binary__".to_string()),
        args: Vec::new(),
        env: HashMap::new(),
        headers: HashMap::new(),
        auth: Default::default(),
        auth_method: Default::default(),
        transport: Some("stdio".to_string()),
        working_dir: None,
        description: Some("broken".to_string()),
        mcpstore: None,
        extra: Map::new(),
    }
}

#[test]
fn setup_scopes_redis_config_to_store_namespace() {
    let store = MCPStore::setup_with_options(StoreOptions {
        store: Some(JsonStoreConfig::redis("redis://127.0.0.1/")),
        namespace: Some("tenant-a".to_string()),
        ..StoreOptions::default()
    })
    .unwrap();

    assert_eq!(store.namespace(), "tenant-a");
    let config = store.kernel.persistence.store_config.try_read().unwrap();
    assert_eq!(config.config["keyspace"], "tenant-a");
}

fn hanging_stdio_config() -> ServerConfig {
    ServerConfig {
        url: None,
        command: Some("sh".to_string()),
        args: vec!["-c".to_string(), "sleep 60".to_string()],
        env: HashMap::new(),
        headers: HashMap::new(),
        auth: Default::default(),
        auth_method: Default::default(),
        transport: Some("stdio".to_string()),
        working_dir: None,
        description: Some("hanging".to_string()),
        mcpstore: None,
        extra: Map::new(),
    }
}

fn stdio_config_with_lifecycle(
    startup_policy: Option<crate::config::StartupPolicy>,
    restart_policy: Option<crate::config::RestartPolicy>,
) -> ServerConfig {
    config_with_lifecycle(stdio_config(), startup_policy, restart_policy)
}

fn config_with_lifecycle(
    mut config: ServerConfig,
    startup_policy: Option<crate::config::StartupPolicy>,
    restart_policy: Option<crate::config::RestartPolicy>,
) -> ServerConfig {
    config.mcpstore = Some(crate::config::McpStoreExtension {
        scopes: ScopeDeclarations::store_only(),
        lifecycle: Some(crate::config::ServiceLifecycleConfig {
            startup_policy,
            restart_policy,
            keep_alive: None,
        }),
        handshake_mode: None,
        protocol_version: None,
        revision: 1,
        extra: Map::new(),
    });
    config
}

fn broken_stdio_config_with_restart_policy(policy: crate::config::RestartPolicy) -> ServerConfig {
    config_with_lifecycle(broken_stdio_config(), None, Some(policy))
}

async fn spawn_openapi_http_fixture() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buffer = vec![0; 8192];
                let Ok(size) = socket.read(&mut buffer).await else {
                    return;
                };
                let request = String::from_utf8_lossy(&buffer[..size]);
                let first_line = request.lines().next().unwrap_or_default();
                let request_lower = request.to_ascii_lowercase();
                let json_bytes = |value: serde_json::Value| value.to_string().into_bytes();
                let (status, body, content_type) = if first_line.starts_with("GET /items ") {
                    (
                        "200 OK",
                        json_bytes(serde_json::json!({"items": ["apple", "pear"]})),
                        "application/json",
                    )
                } else if first_line.starts_with("GET /items/sku-1 ") {
                    (
                        "200 OK",
                        json_bytes(serde_json::json!({"sku": "sku-1", "name": "apple"})),
                        "application/json",
                    )
                } else if first_line.starts_with("GET /plain ") {
                    (
                        "200 OK",
                        b"plain inventory".to_vec(),
                        "text/plain; charset=utf-8",
                    )
                } else if first_line.starts_with("GET /document ") {
                    ("200 OK", b"%PDF fixture".to_vec(), "application/pdf")
                } else if first_line.starts_with("GET /profile ") {
                    (
                        "200 OK",
                        json_bytes(serde_json::json!({
                            "id": "profile-1",
                            "username": "alice",
                            "password": "server-secret",
                            "tokens": ["token-1", "token-2"],
                            "metadata": { "public": "visible", "secret": "hidden" }
                        })),
                        "application/json",
                    )
                } else if first_line.starts_with("GET /invalid-profile ") {
                    (
                        "200 OK",
                        json_bytes(serde_json::json!({
                            "id": 123,
                            "metadata": {},
                            "tags": []
                        })),
                        "application/json",
                    )
                } else if first_line.starts_with("GET /negotiated ") {
                    if request_lower.contains("accept: ")
                        && request_lower.contains("application/json")
                        && request_lower.contains("text/plain")
                        && request_lower.contains("image/png")
                    {
                        (
                            "200 OK",
                            json_bytes(serde_json::json!({"received": "accept"})),
                            "application/json",
                        )
                    } else {
                        (
                            "404 Not Found",
                            json_bytes(serde_json::json!({"error": "bad accept header"})),
                            "application/json",
                        )
                    }
                } else if first_line.starts_with("POST /image ") {
                    ("200 OK", b"png-bytes".to_vec(), "image/png")
                } else if first_line.starts_with("POST /items ")
                    || first_line.starts_with("POST /items?")
                {
                    (
                        "200 OK",
                        json_bytes(serde_json::json!({"created": true, "path": "/items"})),
                        "application/json",
                    )
                } else if first_line.starts_with("POST /profile ") {
                    (
                        "200 OK",
                        json_bytes(serde_json::json!({
                            "id": "profile-1",
                            "username": "alice",
                            "password": "server-secret",
                            "tokens": ["token-1", "token-2"],
                            "metadata": { "public": "visible", "secret": "hidden" }
                        })),
                        "application/json",
                    )
                } else if first_line.starts_with("POST /invalid-profile ") {
                    (
                        "200 OK",
                        json_bytes(serde_json::json!({
                            "id": 123,
                            "metadata": {},
                            "tags": []
                        })),
                        "application/json",
                    )
                } else if first_line.starts_with("POST /forms/urlencoded ") {
                    if request_lower.contains("content-type: application/x-www-form-urlencoded")
                        && request.contains("name=apple")
                    {
                        (
                            "200 OK",
                            json_bytes(serde_json::json!({"received": "urlencoded"})),
                            "application/json",
                        )
                    } else {
                        (
                            "404 Not Found",
                            json_bytes(serde_json::json!({"error": "bad urlencoded body"})),
                            "application/json",
                        )
                    }
                } else if first_line.starts_with("POST /forms/multipart ") {
                    if request_lower.contains("content-type: multipart/form-data")
                        && request.contains("name=\"name\"")
                        && request.contains("apple")
                    {
                        (
                            "200 OK",
                            json_bytes(serde_json::json!({"received": "multipart"})),
                            "application/json",
                        )
                    } else {
                        (
                            "404 Not Found",
                            json_bytes(serde_json::json!({"error": "bad multipart body"})),
                            "application/json",
                        )
                    }
                } else if first_line.starts_with("POST /forms/file ") {
                    if request_lower.contains("content-type: multipart/form-data")
                        && request.contains("name=\"file\"; filename=\"apple.txt\"")
                        && request_lower.contains("content-type: text/plain")
                        && request.contains("apple-bytes")
                    {
                        (
                            "200 OK",
                            json_bytes(serde_json::json!({"received": "file"})),
                            "application/json",
                        )
                    } else {
                        (
                            "404 Not Found",
                            json_bytes(serde_json::json!({"error": "bad multipart file body"})),
                            "application/json",
                        )
                    }
                } else if first_line.starts_with("POST /forms/files ") {
                    if request_lower.contains("content-type: multipart/form-data")
                        && request.contains("name=\"files\"; filename=\"apple.txt\"")
                        && request.contains("name=\"files\"; filename=\"pear.txt\"")
                        && request.contains("apple-bytes")
                        && request.contains("pear-bytes")
                    {
                        (
                            "200 OK",
                            json_bytes(serde_json::json!({"received": "files"})),
                            "application/json",
                        )
                    } else {
                        (
                            "404 Not Found",
                            json_bytes(serde_json::json!({"error": "bad multipart files body"})),
                            "application/json",
                        )
                    }
                } else if first_line.starts_with("POST /forms/text ") {
                    if request_lower.contains("content-type: text/plain")
                        && request.contains("plain-body")
                    {
                        (
                            "200 OK",
                            json_bytes(serde_json::json!({"received": "text"})),
                            "application/json",
                        )
                    } else {
                        (
                            "404 Not Found",
                            json_bytes(serde_json::json!({"error": "bad text body"})),
                            "application/json",
                        )
                    }
                } else if first_line.starts_with("POST /search/a,b?") {
                    if first_line.contains("tag=red")
                        && first_line.contains("tag=blue")
                        && first_line.contains("compact=one%2Ctwo")
                        && request_lower.contains("x-flags: fast,safe")
                    {
                        (
                            "200 OK",
                            json_bytes(serde_json::json!({"received": "parameters"})),
                            "application/json",
                        )
                    } else {
                        (
                            "404 Not Found",
                            json_bytes(serde_json::json!({"error": first_line})),
                            "application/json",
                        )
                    }
                } else if first_line.starts_with("POST /reserved?") {
                    if first_line.contains("raw=https://example.com/a,b;c=1")
                        && first_line.contains("encoded=https%3A%2F%2Fexample.com%2Fa%2Cb%3Bc%3D1")
                    {
                        (
                            "200 OK",
                            json_bytes(serde_json::json!({"received": "reserved"})),
                            "application/json",
                        )
                    } else {
                        (
                            "404 Not Found",
                            json_bytes(serde_json::json!({"error": first_line})),
                            "application/json",
                        )
                    }
                } else if first_line.starts_with("POST /deep?") {
                    if first_line.contains("filter%5Bcolor%5D=red")
                        && first_line.contains("filter%5Bsize%5D=large")
                    {
                        (
                            "200 OK",
                            json_bytes(serde_json::json!({"received": "deep-object"})),
                            "application/json",
                        )
                    } else {
                        (
                            "404 Not Found",
                            json_bytes(serde_json::json!({"error": first_line})),
                            "application/json",
                        )
                    }
                } else if first_line.starts_with("POST /styled/.red.blue/;id=sku-1;id=sku-2 ") {
                    (
                        "200 OK",
                        json_bytes(serde_json::json!({"received": "styled-path"})),
                        "application/json",
                    )
                } else {
                    (
                        "404 Not Found",
                        json_bytes(serde_json::json!({"error": first_line})),
                        "application/json",
                    )
                };
                let header = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(header.as_bytes()).await;
                let _ = socket.write_all(&body).await;
            });
        }
    });
    format!("http://{addr}")
}

async fn spawn_openapi_slow_http_fixture() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let mut buffer = vec![0; 1024];
        let _ = socket.read(&mut buffer).await;
        tokio::time::sleep(Duration::from_millis(250)).await;
        let body = br#"{"ok":true}"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let _ = socket.write_all(response.as_bytes()).await;
        let _ = socket.write_all(body).await;
    });
    format!("http://{addr}")
}

async fn spawn_openapi_auth_http_fixture() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buffer = vec![0; 8192];
                let Ok(size) = socket.read(&mut buffer).await else {
                    return;
                };
                let request = String::from_utf8_lossy(&buffer[..size]);
                let first_line = request.lines().next().unwrap_or_default();
                let authorized = request.lines().any(|line| {
                    line.split_once(':')
                        .map(|(name, value)| {
                            name.eq_ignore_ascii_case("x-api-key") && value.trim() == "secret"
                        })
                        .unwrap_or(false)
                });
                let (status, body) = if !authorized {
                    (
                        "401 Unauthorized",
                        serde_json::json!({"error": "missing api key"}).to_string(),
                    )
                } else if first_line.starts_with("GET /secure/items ") {
                    (
                        "200 OK",
                        serde_json::json!({"items": ["secured"]}).to_string(),
                    )
                } else if first_line.starts_with("POST /secure/items ") {
                    ("200 OK", serde_json::json!({"created": true}).to_string())
                } else {
                    (
                        "404 Not Found",
                        serde_json::json!({"error": first_line}).to_string(),
                    )
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            });
        }
    });
    format!("http://{addr}")
}

async fn spawn_openapi_spec_ref_fixture() -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");
    let components_requests = Arc::new(AtomicUsize::new(0));
    let base_url_for_task = base_url.clone();
    let components_requests_for_task = components_requests.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let base_url = base_url_for_task.clone();
            let components_requests = components_requests_for_task.clone();
            tokio::spawn(async move {
                let mut buffer = vec![0; 8192];
                let Ok(size) = socket.read(&mut buffer).await else {
                    return;
                };
                let request = String::from_utf8_lossy(&buffer[..size]);
                let first_line = request.lines().next().unwrap_or_default();
                let (status, body, content_type) = if first_line.starts_with("GET /openapi.json ") {
                    (
                        "200 OK",
                        serde_json::json!({
                            "openapi": "3.0.0",
                            "info": { "title": "External Refs", "version": "2026.1" },
                            "servers": [{ "url": base_url }],
                            "paths": {
                                "/items/{id}": {
                                    "parameters": [{ "$ref": "components.json#/components/parameters/ItemId" }],
                                    "get": {
                                        "operationId": "getItemByExternalRef",
                                        "parameters": [{ "$ref": "components.json#/components/parameters/Verbose" }],
                                        "responses": {
                                            "200": {
                                                "description": "ok",
                                                "content": {
                                                    "application/json": { "schema": { "$ref": "components.json#/components/schemas/Item" } }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        })
                        .to_string(),
                        "application/json",
                    )
                } else if first_line.starts_with("GET /openapi-yaml-ref.yaml ") {
                    (
                        "200 OK",
                        format!(
                            r#"openapi: 3.0.0
info:
  title: External YAML Refs
  version: '2026.1'
servers:
  - url: {base_url}
paths:
  /items/{{id}}:
    parameters:
      - $ref: components.yaml#/components/parameters/ItemId
    get:
      operationId: getItemByExternalYamlRef
      responses:
        '200':
          description: ok
          content:
            application/json:
              schema:
                $ref: components.yaml#/components/schemas/Item
"#
                        ),
                        "application/yaml",
                    )
                } else if first_line.starts_with("GET /components.json ") {
                    components_requests.fetch_add(1, Ordering::SeqCst);
                    (
                        "200 OK",
                        serde_json::json!({
                            "components": {
                                "parameters": {
                                    "ItemId": {
                                        "name": "id",
                                        "in": "path",
                                        "required": true,
                                        "schema": { "$ref": "#/components/schemas/ItemId" }
                                    },
                                    "Verbose": {
                                        "name": "verbose",
                                        "in": "query",
                                        "schema": { "type": "boolean" }
                                    }
                                },
                                "schemas": {
                                    "ItemId": { "type": "string", "description": "external item id" },
                                    "Item": {
                                        "type": "object",
                                        "properties": {
                                            "id": { "$ref": "#/components/schemas/ItemId" },
                                            "name": { "type": "string" }
                                        }
                                    }
                                }
                            }
                        })
                        .to_string(),
                        "application/json",
                    )
                } else if first_line.starts_with("GET /components.yaml ") {
                    components_requests.fetch_add(1, Ordering::SeqCst);
                    (
                        "200 OK",
                        r#"components:
  parameters:
    ItemId:
      name: id
      in: path
      required: true
      schema:
        $ref: '#/components/schemas/ItemId'
  schemas:
    ItemId:
      type: string
      description: external YAML item id
    Item:
      type: object
      properties:
        id:
          $ref: '#/components/schemas/ItemId'
        name:
          type: string
"#
                        .to_string(),
                        "application/yaml",
                    )
                } else if first_line.starts_with("GET /items/sku-1 ")
                    || first_line.starts_with("GET /items/sku-1?")
                {
                    (
                        "200 OK",
                        serde_json::json!({"id": "sku-1", "name": "apple"}).to_string(),
                        "application/json",
                    )
                } else {
                    (
                        "404 Not Found",
                        serde_json::json!({"error": first_line}).to_string(),
                        "application/json",
                    )
                };
                let header = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(header.as_bytes()).await;
                let _ = socket.write_all(body.as_bytes()).await;
            });
        }
    });
    (base_url, components_requests)
}

async fn spawn_openapi_conditional_ref_fixture() -> (String, Arc<AtomicUsize>, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");
    let components_requests = Arc::new(AtomicUsize::new(0));
    let conditional_requests = Arc::new(AtomicUsize::new(0));
    let base_url_for_task = base_url.clone();
    let components_requests_for_task = components_requests.clone();
    let conditional_requests_for_task = conditional_requests.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let base_url = base_url_for_task.clone();
            let components_requests = components_requests_for_task.clone();
            let conditional_requests = conditional_requests_for_task.clone();
            tokio::spawn(async move {
                let mut buffer = vec![0; 8192];
                let Ok(size) = socket.read(&mut buffer).await else {
                    return;
                };
                let request = String::from_utf8_lossy(&buffer[..size]);
                let first_line = request.lines().next().unwrap_or_default();
                if first_line.starts_with("GET /openapi.json ") {
                    let body = serde_json::json!({
                        "openapi": "3.0.0",
                        "info": { "title": "Conditional External Refs", "version": "2026.1" },
                        "servers": [{ "url": base_url }],
                        "paths": {
                            "/items/{id}": {
                                "get": {
                                    "operationId": "getItemByConditionalExternalRef",
                                    "responses": {
                                        "200": {
                                            "description": "ok",
                                            "content": {
                                                "application/json": { "schema": { "$ref": "components.json#/components/schemas/Item" } }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    })
                    .to_string();
                    let header = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = socket.write_all(header.as_bytes()).await;
                    let _ = socket.write_all(body.as_bytes()).await;
                    return;
                }

                if first_line.starts_with("GET /components.json ") {
                    components_requests.fetch_add(1, Ordering::SeqCst);
                    if request.contains("if-none-match: \"components-v1\"")
                        || request.contains("If-None-Match: \"components-v1\"")
                    {
                        conditional_requests.fetch_add(1, Ordering::SeqCst);
                        let response = "HTTP/1.1 304 Not Modified\r\netag: \"components-v1\"\r\nlast-modified: Tue, 01 Jan 2030 00:00:00 GMT\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
                        let _ = socket.write_all(response.as_bytes()).await;
                        return;
                    }

                    let body = serde_json::json!({
                        "components": {
                            "schemas": {
                                "ItemId": { "type": "string", "description": "conditional external item id" },
                                "Item": {
                                    "type": "object",
                                    "properties": {
                                        "id": { "$ref": "#/components/schemas/ItemId" }
                                    }
                                }
                            }
                        }
                    })
                    .to_string();
                    let header = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\netag: \"components-v1\"\r\nlast-modified: Tue, 01 Jan 2030 00:00:00 GMT\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = socket.write_all(header.as_bytes()).await;
                    let _ = socket.write_all(body.as_bytes()).await;
                    return;
                }

                let body = serde_json::json!({"error": first_line}).to_string();
                let response = format!(
                    "HTTP/1.1 404 Not Found\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            });
        }
    });
    (base_url, components_requests, conditional_requests)
}

async fn spawn_openapi_yaml_fixture() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");
    let base_url_for_task = base_url.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let base_url = base_url_for_task.clone();
            tokio::spawn(async move {
                let mut buffer = vec![0; 8192];
                let Ok(size) = socket.read(&mut buffer).await else {
                    return;
                };
                let request = String::from_utf8_lossy(&buffer[..size]);
                let first_line = request.lines().next().unwrap_or_default();
                let (status, body, content_type) = if first_line.starts_with("GET /openapi.yaml ") {
                    (
                        "200 OK",
                        format!(
                            r#"openapi: 3.0.0
info:
  title: YAML Inventory
  version: '2026.1'
servers:
  - url: {base_url}
paths:
  /items:
    get:
      operationId: listYamlItems
      responses:
        '200':
          description: ok
          content:
            application/json:
              schema:
                type: object
"#
                        )
                        .into_bytes(),
                        "application/yaml",
                    )
                } else if first_line.starts_with("GET /items ") {
                    (
                        "200 OK",
                        serde_json::json!({"items": ["yaml"]})
                            .to_string()
                            .into_bytes(),
                        "application/json",
                    )
                } else {
                    (
                        "404 Not Found",
                        serde_json::json!({"error": first_line})
                            .to_string()
                            .into_bytes(),
                        "application/json",
                    )
                };
                let header = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(header.as_bytes()).await;
                let _ = socket.write_all(&body).await;
            });
        }
    });
    base_url
}

async fn copy_cache_snapshot(source: &MCPStore, target: &MCPStore) {
    let snapshot = source.kv().snapshot().await.unwrap();
    for (entity_type, entries) in snapshot.entities {
        for (key, value) in entries {
            target
                .kv()
                .put_entity(&entity_type, &key, value)
                .await
                .unwrap();
        }
    }
    for (relation_type, entries) in snapshot.relations {
        for (key, value) in entries {
            target
                .kv()
                .put_relation(&relation_type, &key, value)
                .await
                .unwrap();
        }
    }
    for (state_type, entries) in snapshot.states {
        for (key, value) in entries {
            target
                .kv()
                .put_state(&state_type, &key, value)
                .await
                .unwrap();
        }
    }
    for (event_type, entries) in snapshot.events {
        for (key, value) in entries {
            target
                .kv()
                .put_event(&event_type, &key, value)
                .await
                .unwrap();
        }
    }
}

fn agent_only_config(agent_id: &str) -> ServerConfig {
    let mut config = stdio_config();
    config.mcpstore = Some(McpStoreExtension {
        scopes: ScopeDeclarations {
            store: None,
            agents: HashMap::from([(agent_id.to_string(), ScopeDescriptor::default())]),
        },
        lifecycle: None,
        handshake_mode: None,
        protocol_version: None,
        revision: 1,
        extra: Map::new(),
    });
    config
}

#[tokio::test]
async fn add_service_writes_definition_and_instance_cache_layers() {
    let path = temp_config_path();
    let store = MCPStore::setup(Some(&path)).unwrap();
    store.add_service("svc", stdio_config()).await.unwrap();
    let instance_id = store_instance_id("svc");

    assert!(store
        .kv()
        .get_entity("service_definitions", "svc")
        .await
        .unwrap()
        .is_some());
    assert!(store
        .kv()
        .get_entity("service_instances", &instance_id.to_string())
        .await
        .unwrap()
        .is_some());
    assert!(store
        .kv()
        .get_state("service_state", &format!("{instance_id}@control"))
        .await
        .unwrap()
        .is_some());

    std::fs::remove_file(path).ok();
}

#[tokio::test]
async fn explicit_agent_scope_writes_agent_instance_relation() {
    let path = temp_config_path();
    let store = MCPStore::setup(Some(&path)).unwrap();
    store
        .add_service("svc", agent_only_config("agent-a"))
        .await
        .unwrap();
    let instance_id = instance_id("svc", agent_scope("agent-a"));

    let relation = store
        .kv()
        .get_relation("agent_instances", "agent-a")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        relation["instances"][0]["instance_id"],
        instance_id.to_string()
    );
    assert_eq!(relation["instances"][0]["service_name"], "svc");
    assert_eq!(
        relation["instances"][0]["scope"],
        serde_json::json!({
            "type": "agent",
            "agent_id": "agent-a"
        })
    );

    std::fs::remove_file(path).ok();
}

#[tokio::test]
async fn remove_service_clears_definition_and_all_instance_cache() {
    let path = temp_config_path();
    let store = MCPStore::setup(Some(&path)).unwrap();
    let mut config = stdio_config();
    config.mcpstore = Some(McpStoreExtension {
        scopes: ScopeDeclarations {
            store: Some(ScopeDescriptor::default()),
            agents: HashMap::from([("agent-a".to_string(), ScopeDescriptor::default())]),
        },
        lifecycle: None,
        handshake_mode: None,
        protocol_version: None,
        revision: 1,
        extra: Map::new(),
    });
    store.add_service("svc", config).await.unwrap();
    let store_id = store_instance_id("svc");
    let agent_id = instance_id("svc", agent_scope("agent-a"));

    store.remove_service("svc").await.unwrap();

    assert!(store
        .kv()
        .get_entity("service_definitions", "svc")
        .await
        .unwrap()
        .is_none());
    for instance_id in [store_id, agent_id] {
        assert!(store
            .kv()
            .get_entity("service_instances", &instance_id.to_string())
            .await
            .unwrap()
            .is_none());
        assert!(store
            .kv()
            .get_state("service_state", &format!("{instance_id}@control"))
            .await
            .unwrap()
            .is_none());
    }
    assert_eq!(
        store
            .kv()
            .get_relation("agent_instances", "agent-a")
            .await
            .unwrap()
            .unwrap()["instances"],
        serde_json::json!([])
    );
    assert!(store.show_config().await.unwrap()["mcpServers"]
        .get("svc")
        .is_none());

    std::fs::remove_file(path).ok();
}

#[tokio::test]
async fn db_source_add_lands_after_control_panel_consumes_the_event() {
    let _shared_store = super::shared_store_test_guard().lock().await;
    let path = temp_config_path();
    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: Some(path.clone()),
        store: Some(JsonStoreConfig::shared_memory()),
        namespace: Some(format!("test-db-source-{}", uuid::Uuid::new_v4())),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();

    store.add_service("svc", stdio_config()).await.unwrap();
    wait_for_definition(&store, "svc").await;

    assert!(Path::new(&path).exists());
    assert!(store
        .kv()
        .get_entity("service_definitions", "svc")
        .await
        .unwrap()
        .is_some());
    let saved = store.kernel.control.config_manager.load_or_empty().unwrap();
    assert!(saved.mcp_servers.contains_key("svc"));
    std::fs::remove_file(&path).ok();
}

#[tokio::test]
async fn db_source_hydrates_definition_instance_tools_and_status() {
    let _shared_store = super::shared_store_test_guard().lock().await;
    let source_path = temp_config_path();
    let source = MCPStore::setup_with_options(StoreOptions {
        config_path: Some(source_path.clone()),
        store: Some(JsonStoreConfig::memory()),
        namespace: Some(format!("db-seed-{}", uuid::Uuid::new_v4())),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();
    source.add_service("svc", stdio_config()).await.unwrap();
    let instance_id = store_instance_id("svc");
    let tool_infos = vec![crate::registry::ToolInfo {
        name: "echo".to_string(),
        title: None,
        description: "echo".to_string(),
        input_schema: serde_json::json!({"type": "object"}),
        output_schema: None,
        annotations: None,
        icons: None,
        meta: None,
    }];
    source
        .upsert_instance_tools_projection(instance_id, &tool_infos)
        .await
        .unwrap();
    source
        .upsert_instance_tools_projection(
            instance_id,
            &source.list_tools(instance_id).await.unwrap(),
        )
        .await
        .unwrap();
    source
        .kernel
        .control
        .state
        .dispatch(
            instance_id,
            crate::state::ServiceStateEvent::StartRequested,
            1,
        )
        .await
        .unwrap();
    source
        .kernel
        .control
        .state
        .dispatch(
            instance_id,
            crate::state::ServiceStateEvent::TransportConnected,
            2,
        )
        .await
        .unwrap();
    source
        .kernel
        .control
        .state
        .dispatch(
            instance_id,
            crate::state::ServiceStateEvent::HealthObserved {
                health: crate::state::HealthState::Healthy,
                metrics: crate::state::HealthMetrics::default(),
                failure: None,
            },
            3,
        )
        .await
        .unwrap();
    source
        .kernel
        .control
        .state
        .dispatch(
            instance_id,
            crate::state::ServiceStateEvent::ToolSyncSucceeded {
                tools: vec!["echo".to_string()],
            },
            4,
        )
        .await
        .unwrap();

    let db = MCPStore::setup_with_options(StoreOptions {
        config_path: None,
        store: Some(JsonStoreConfig::shared_memory()),
        namespace: Some(format!("db-read-{}", uuid::Uuid::new_v4())),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();
    copy_cache_snapshot(&source, &db).await;
    // Reads never rebuild; hydration is the startup contract (load_from_config).
    db.load_from_db().await.unwrap();

    let instances = db.list_scope_instances(&store_scope()).await.unwrap();
    assert_eq!(instances.len(), 1);
    assert_eq!(instances[0].instance_id, instance_id);
    assert_eq!(db.list_tools(instance_id).await.unwrap()[0].name, "echo");
    let state = db
        .kernel
        .control
        .state
        .get_display(instance_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(state.health, crate::state::HealthState::Healthy);
    assert_eq!(
        db.show_config().await.unwrap()["mcpServers"]["svc"]["command"],
        "echo"
    );

    std::fs::remove_file(source_path).ok();
}

#[tokio::test(flavor = "multi_thread")]
async fn reconcile_load_tolerates_concurrent_tool_projection_writes() {
    // Boot-connect-storm torn read, kept as a regression: load_from_db used to
    // read tool entities before instance_tools relations, so a fresh relation
    // landing between the two scans failed the whole rebuild with
    // "references missing tool" — freezing the read view on the last-good
    // snapshot while every referenced tool existed. The reader must snapshot
    // the pointer (relation) before the pointee (tool entities); this hammers
    // both sides concurrently and fails on any torn rebuild.
    let _shared_store = super::shared_store_test_guard().lock().await;
    let store = std::sync::Arc::new(
        MCPStore::setup_with_options(StoreOptions {
            config_path: None,
            store: Some(JsonStoreConfig::shared_memory()),
            namespace: Some(format!("reconcile-order-{}", uuid::Uuid::new_v4())),
            diagnostics: None,
            panel: PanelRole::ControlPanel,
        })
        .unwrap(),
    );
    store.add_service("svc", stdio_config()).await.unwrap();
    let instance_id = store_instance_id("svc");

    let writer = {
        let store = std::sync::Arc::clone(&store);
        tokio::spawn(async move {
            for round in 0..60u32 {
                let tools: Vec<crate::registry::ToolInfo> = (0..4)
                    .map(|i| {
                        let name = format!("t{round}-{i}");
                        crate::registry::ToolInfo {
                            name: name.clone(),
                            title: None,
                            description: format!("{name} description"),
                            input_schema: serde_json::json!({"type": "object"}),
                            output_schema: None,
                            annotations: None,
                            icons: None,
                            meta: None,
                        }
                    })
                    .collect();
                store
                    .upsert_instance_tools_projection(instance_id, &tools)
                    .await
                    .unwrap();
                tokio::time::sleep(std::time::Duration::from_millis(2)).await;
            }
        })
    };
    let mut loads = 0u32;
    while !writer.is_finished() {
        store
            .load_from_db()
            .await
            .expect("load_from_db must stay consistent while tool projections are written");
        loads += 1;
    }
    writer.await.unwrap();
    assert!(
        loads > 5,
        "reader should loop while the writer runs (loads={loads})"
    );
}

#[tokio::test]
async fn registry_change_feed_converges_remote_kv_write() {
    // Dual-panel scenario in one process: two registries over the same shared
    // KV. A write by one (as the control panel does) must reach the other's
    // read view via the change feed, not the 30s floor — well within 2s.
    let _shared_store = super::shared_store_test_guard().lock().await;
    let namespace = format!("feed-{}", uuid::Uuid::new_v4());
    let observer = MCPStore::setup_with_options(StoreOptions {
        config_path: None,
        store: Some(JsonStoreConfig::shared_memory()),
        namespace: Some(namespace.clone()),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();
    // Startup contract: hydration + reconcile loop + registry change feed.
    observer.load_from_config().await.unwrap();

    let writer = MCPStore::setup_with_options(StoreOptions {
        config_path: None,
        store: Some(JsonStoreConfig::shared_memory()),
        namespace: Some(namespace),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();
    writer.add_service("svc", stdio_config()).await.unwrap();

    wait_for_instance(&observer, store_instance_id("svc"), true).await;
}

#[tokio::test]
async fn local_reset_preserves_kv_schema_marker() {
    let path = temp_config_path();
    let store = MCPStore::setup(Some(&path)).unwrap();
    store
        .kv()
        .put_entity(
            "clients",
            "client-a",
            serde_json::json!({"client_id": "client-a"}),
        )
        .await
        .unwrap();

    store.reset_config().await.unwrap();

    assert!(store
        .kv()
        .get_entity("clients", "client-a")
        .await
        .unwrap()
        .is_none());
    assert_eq!(
        store
            .kv()
            .get_state(crate::kv::layer::KV_SCHEMA_STATE, "current")
            .await
            .unwrap(),
        Some(serde_json::json!({
            "version": crate::kv::layer::KV_SCHEMA_VERSION
        }))
    );

    std::fs::remove_file(path).ok();
}

#[tokio::test]
async fn openapi_import_persists_shared_analysis_result() {
    let base_url = spawn_openapi_http_fixture().await;
    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: None,
        store: Some(JsonStoreConfig::memory()),
        namespace: Some(format!("openapi-import-{}", uuid::Uuid::new_v4())),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();
    let spec = serde_json::json!({
        "openapi": "3.0.0",
        "info": { "title": "Inventory", "version": "2026.1" },
        "servers": [{ "url": base_url }],
        "paths": {
            "/items": {
                "get": { "operationId": "listItems", "summary": "List items" },
                "post": { "operationId": "createItem", "requestBody": { "required": true } }
            },
            "/items/{sku}": {
                "get": {
                    "parameters": [{ "name": "sku", "in": "path", "required": true, "schema": { "type": "string" } }]
                }
            }
        }
    });

    let result = store
        .import_openapi_service_from_spec("inventory", "memory://inventory", spec)
        .await
        .unwrap();
    let instance_id = store_instance_id("inventory");
    let pending = store.find_instance(instance_id).await.unwrap();
    assert_eq!(pending.applied_config_revision, None);
    assert!(pending.tools.is_empty());
    assert!(store
        .kernel
        .runtime
        .applied_openapi_configs
        .read()
        .await
        .get(&instance_id)
        .is_none());
    let pending_entity = store
        .kv()
        .get_entity("service_instances", &instance_id.to_string())
        .await
        .unwrap()
        .unwrap();
    assert!(pending_entity["applied_config_revision"].is_null());
    let pending_state = store
        .kernel
        .control
        .state
        .get(instance_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pending_state.phase, crate::state::RuntimePhase::Stopped);
    assert!(store
        .kv()
        .get_relation("instance_tools", &instance_id.to_string())
        .await
        .unwrap()
        .is_none());

    store.connect_service(instance_id).await.unwrap();

    assert_eq!(result.service_name, "inventory");
    assert_eq!(result.total_endpoints, 3);
    assert_eq!(result.component_types.tools, 1);
    assert_eq!(result.component_types.resources, 1);
    assert_eq!(result.component_types.resource_templates, 1);
    assert!(result.runtime_executable);

    let service = store.find_instance(instance_id).await.unwrap();
    assert_eq!(service.transport, "openapi");
    let connected_state = store
        .kernel
        .control
        .state
        .get(instance_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(connected_state.phase, crate::state::RuntimePhase::Running);
    assert_eq!(connected_state.health, crate::state::HealthState::Unknown);
    assert_eq!(
        connected_state.health_metrics,
        crate::state::HealthMetrics::default()
    );
    assert_eq!(
        service.applied_config_revision,
        Some(service.config_revision)
    );
    let applied_entity = store
        .kv()
        .get_entity("service_instances", &instance_id.to_string())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        applied_entity["applied_config_revision"],
        serde_json::to_value(service.config_revision).unwrap()
    );

    let tools = store.list_tools(instance_id).await.unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, "createItem");

    let call_result = store
        .call_tool(
            store_instance_id("inventory"),
            "createItem",
            serde_json::json!({"body": {"sku": "sku-1", "name": "apple"}}),
        )
        .await
        .unwrap();
    assert!(!call_result.is_error);
    let crate::transport::ContentItem::Text { text, .. } = &call_result.content[0] else {
        panic!("expected text content");
    };
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(text).unwrap()["created"],
        serde_json::json!(true)
    );
    let observed_state = store
        .kernel
        .control
        .state
        .get(instance_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(observed_state.health, crate::state::HealthState::Healthy);
    assert_eq!(
        observed_state.health_metrics,
        crate::state::HealthMetrics::default()
    );

    let resources = store
        .list_resources(store_instance_id("inventory"))
        .await
        .unwrap();
    assert_eq!(resources[0].uri, "openapi://inventory/listItems");
    let resource = store
        .read_resource(
            store_instance_id("inventory"),
            "openapi://inventory/listItems",
        )
        .await
        .unwrap();
    assert!(resource["contents"][0]["text"]
        .as_str()
        .unwrap()
        .contains("apple"));

    let templates = store
        .list_resource_templates(store_instance_id("inventory"))
        .await
        .unwrap();
    assert_eq!(
        templates[0].uri_template,
        "openapi://inventory/get_items_sku/{sku}"
    );
    let templated = store
        .read_resource(
            store_instance_id("inventory"),
            "openapi://inventory/get_items_sku/sku-1",
        )
        .await
        .unwrap();
    assert!(templated["contents"][0]["text"]
        .as_str()
        .unwrap()
        .contains("sku-1"));
    assert!(store
        .read_resource(
            store_instance_id("inventory"),
            "openapi://inventory/get_items_sku"
        )
        .await
        .unwrap_err()
        .to_string()
        .contains("expected 1 path parameter"));
    assert!(store
        .read_resource(
            store_instance_id("inventory"),
            "openapi://inventory/get_items_sku/sku-1/extra"
        )
        .await
        .unwrap_err()
        .to_string()
        .contains("expected 1 path parameter"));

    let persisted = store
        .get_openapi_import("inventory")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(persisted.spec_info.title.as_deref(), Some("Inventory"));
    let last_import = store.last_openapi_import().await.unwrap().unwrap();
    assert_eq!(last_import.service_name, "inventory");
    assert_eq!(store.list_openapi_imports().await.unwrap().len(), 1);

    let inspect = store.kv_inspect().await.unwrap();
    assert_eq!(
        inspect["counts"]["states"]["openapi_import_context"],
        serde_json::json!(1)
    );
    assert_eq!(
        inspect["counts"]["states"]["openapi_imports"],
        serde_json::json!(1)
    );
    assert_eq!(
        inspect["counts"]["events"]["openapi_imports"],
        serde_json::json!(1)
    );
    assert_eq!(
        inspect["counts"]["entities"]["service_definitions"],
        serde_json::json!(1)
    );
    assert_eq!(inspect["counts"]["entities"]["tools"], serde_json::json!(1));
}

#[tokio::test]
async fn openapi_last_import_tracks_latest_successful_import() {
    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: None,
        store: Some(JsonStoreConfig::memory()),
        namespace: Some(format!("openapi-last-import-{}", uuid::Uuid::new_v4())),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();

    assert!(store.last_openapi_import().await.unwrap().is_none());

    let spec = |title: &str| {
        serde_json::json!({
            "openapi": "3.0.0",
            "info": {"title": title, "version": "1.0"},
            "paths": {
                "/ping": {
                    "get": {"operationId": "ping"}
                }
            }
        })
    };

    store
        .import_openapi_service_from_spec("alpha", "memory://alpha", spec("Alpha"))
        .await
        .unwrap();
    assert_eq!(
        store
            .last_openapi_import()
            .await
            .unwrap()
            .unwrap()
            .service_name,
        "alpha"
    );

    store
        .import_openapi_service_from_spec("beta", "memory://beta", spec("Beta"))
        .await
        .unwrap();
    assert_eq!(
        store
            .last_openapi_import()
            .await
            .unwrap()
            .unwrap()
            .service_name,
        "beta"
    );
}

#[tokio::test]
async fn removing_openapi_service_clears_import_state() {
    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: None,
        store: Some(JsonStoreConfig::memory()),
        namespace: Some(format!("openapi-remove-import-{}", uuid::Uuid::new_v4())),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();
    let spec = serde_json::json!({
        "openapi": "3.0.0",
        "info": {"title": "Inventory", "version": "1.0"},
        "paths": {
            "/items": {
                "get": {"operationId": "listItems"}
            }
        }
    });

    store
        .import_openapi_service_from_spec("inventory", "memory://inventory", spec)
        .await
        .unwrap();
    assert!(store
        .get_openapi_import("inventory")
        .await
        .unwrap()
        .is_some());
    assert!(store.last_openapi_import().await.unwrap().is_some());

    store.remove_service("inventory").await.unwrap();

    assert!(store
        .get_openapi_import("inventory")
        .await
        .unwrap()
        .is_none());
    assert!(store.last_openapi_import().await.unwrap().is_none());
}

#[tokio::test]
async fn openapi_import_rejects_existing_definition_without_mutating_sibling_scopes() {
    let path = temp_config_path();
    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: Some(path.clone()),
        store: Some(JsonStoreConfig::memory()),
        namespace: Some(format!("openapi-duplicate-{}", uuid::Uuid::new_v4())),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();
    let mut config = stdio_config();
    config.mcpstore = Some(McpStoreExtension {
        scopes: ScopeDeclarations {
            store: Some(ScopeDescriptor::default()),
            agents: HashMap::from([
                ("agent-1".to_string(), ScopeDescriptor::default()),
                ("agent-2".to_string(), ScopeDescriptor::default()),
            ]),
        },
        lifecycle: None,
        handshake_mode: None,
        protocol_version: None,
        revision: 1,
        extra: Map::new(),
    });
    store.add_service("inventory", config).await.unwrap();

    let definition_before = store
        .kernel
        .control
        .registry
        .find_definition("inventory")
        .await
        .unwrap();
    let instances_before = store
        .kernel
        .control
        .registry
        .list_instances()
        .await
        .into_iter()
        .map(|instance| (instance.instance_id, instance))
        .collect::<HashMap<_, _>>();
    let definition_cache_before = store
        .kv()
        .get_entity("service_definitions", "inventory")
        .await
        .unwrap()
        .unwrap();
    let mut instance_projection_before = HashMap::new();
    let mut connectivity_before = HashMap::new();
    for instance_id in instances_before.keys().copied() {
        instance_projection_before.insert(
            instance_id,
            store
                .kv()
                .get_entity("service_instances", &instance_id.to_string())
                .await
                .unwrap()
                .unwrap(),
        );
        connectivity_before.insert(
            instance_id,
            store.kernel.execution.pool.is_connected(instance_id).await,
        );
    }
    let config_before = store.show_config().await.unwrap();

    let error = store
        .import_openapi_service_from_spec(
            "inventory",
            "memory://inventory",
            serde_json::json!({
                "openapi": "3.0.0",
                "info": {"title": "Duplicate Inventory", "version": "1.0"},
                "paths": {
                    "/items": {
                        "get": {"operationId": "listItems"}
                    }
                }
            }),
        )
        .await
        .unwrap_err();

    assert!(error
        .to_string()
        .contains("Service definition already exists: inventory"));
    assert_eq!(
        store
            .kernel
            .control
            .registry
            .find_definition("inventory")
            .await
            .unwrap(),
        definition_before
    );
    assert_eq!(
        store
            .kernel
            .control
            .registry
            .list_instances()
            .await
            .into_iter()
            .map(|instance| (instance.instance_id, instance))
            .collect::<HashMap<_, _>>(),
        instances_before
    );
    assert_eq!(
        store
            .kv()
            .get_entity("service_definitions", "inventory")
            .await
            .unwrap()
            .unwrap(),
        definition_cache_before
    );
    for (instance_id, stored_before) in instance_projection_before {
        assert_eq!(
            store
                .kv()
                .get_entity("service_instances", &instance_id.to_string())
                .await
                .unwrap()
                .unwrap(),
            stored_before
        );
        assert_eq!(
            store.kernel.execution.pool.is_connected(instance_id).await,
            connectivity_before[&instance_id]
        );
    }
    assert_eq!(store.show_config().await.unwrap(), config_before);
    assert!(store
        .get_openapi_import("inventory")
        .await
        .unwrap()
        .is_none());
    assert!(store.last_openapi_import().await.unwrap().is_none());
    assert!(store
        .kv()
        .get_all_events_async("openapi_imports")
        .await
        .unwrap()
        .is_empty());

    std::fs::remove_file(path).ok();
}

#[tokio::test]
async fn openapi_import_bundles_external_http_refs() {
    let (base_url, components_requests) = spawn_openapi_spec_ref_fixture().await;
    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: None,
        store: Some(JsonStoreConfig::memory()),
        namespace: Some(format!("openapi-external-ref-{}", uuid::Uuid::new_v4())),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();

    let result = store
        .import_openapi_service("external", &format!("{base_url}/openapi.json"))
        .await
        .unwrap();
    store
        .connect_service(store_instance_id("external"))
        .await
        .unwrap();

    assert_eq!(result.total_endpoints, 1);
    assert_eq!(result.component_types.resource_templates, 1);
    let component = &result.components[0];
    assert_eq!(component.name, "getItemByExternalRef");
    assert_eq!(
        component.input_schema["properties"]["id"],
        serde_json::json!({
            "type": "string",
            "description": "external item id",
            "x_mcpstore_parameter_in": "path"
        })
    );
    assert_eq!(
        component.input_schema["properties"]["verbose"]["type"],
        serde_json::json!("boolean")
    );

    let call_result = store
        .read_resource(
            store_instance_id("external"),
            "openapi://external/getItemByExternalRef/sku-1",
        )
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(
            call_result["contents"][0]["text"].as_str().unwrap()
        )
        .unwrap()["id"],
        serde_json::json!("sku-1")
    );
    assert_eq!(components_requests.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn openapi_import_bundles_external_yaml_http_refs() {
    let (base_url, components_requests) = spawn_openapi_spec_ref_fixture().await;
    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: None,
        store: Some(JsonStoreConfig::memory()),
        namespace: Some(format!(
            "openapi-external-yaml-ref-{}",
            uuid::Uuid::new_v4()
        )),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();

    let result = store
        .import_openapi_service(
            "external-yaml",
            &format!("{base_url}/openapi-yaml-ref.yaml"),
        )
        .await
        .unwrap();
    store
        .connect_service(store_instance_id("external-yaml"))
        .await
        .unwrap();

    assert_eq!(result.total_endpoints, 1);
    assert_eq!(result.component_types.resource_templates, 1);
    let component = &result.components[0];
    assert_eq!(component.name, "getItemByExternalYamlRef");
    assert_eq!(
        component.input_schema["properties"]["id"],
        serde_json::json!({
            "type": "string",
            "description": "external YAML item id",
            "x_mcpstore_parameter_in": "path"
        })
    );

    let call_result = store
        .read_resource(
            store_instance_id("external-yaml"),
            "openapi://external-yaml/getItemByExternalYamlRef/sku-1",
        )
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(
            call_result["contents"][0]["text"].as_str().unwrap()
        )
        .unwrap()["id"],
        serde_json::json!("sku-1")
    );
    assert_eq!(components_requests.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn openapi_import_bundles_external_file_refs() {
    let base_url = spawn_openapi_http_fixture().await;
    let fixture_dir = std::env::temp_dir().join(format!(
        "mcpstore-openapi-file-ref-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(fixture_dir.join("components")).unwrap();
    let spec_path = fixture_dir.join("openapi.yaml");
    let components_path = fixture_dir.join("components").join("shared.yaml");
    std::fs::write(
        &components_path,
        r#"components:
  parameters:
    ItemId:
      name: id
      in: path
      required: true
      schema:
        $ref: '#/components/schemas/ItemId'
  schemas:
    ItemId:
      type: string
      description: local file item id
    Item:
      type: object
      properties:
        sku:
          $ref: '#/components/schemas/ItemId'
        name:
          type: string
"#,
    )
    .unwrap();
    std::fs::write(
        &spec_path,
        format!(
            r#"openapi: 3.0.0
info:
  title: Local File Refs
  version: '2026.1'
servers:
  - url: {base_url}
paths:
  /items/{{id}}:
    parameters:
      - $ref: components/shared.yaml#/components/parameters/ItemId
    get:
      operationId: getItemByLocalFileRef
      responses:
        '200':
          description: ok
          content:
            application/json:
              schema:
                $ref: components/shared.yaml#/components/schemas/Item
"#
        ),
    )
    .unwrap();

    let file_url = reqwest::Url::from_file_path(&spec_path)
        .unwrap()
        .to_string();
    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: None,
        store: Some(JsonStoreConfig::memory()),
        namespace: Some(format!("openapi-file-ref-{}", uuid::Uuid::new_v4())),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();

    let result = store
        .import_openapi_service("file-ref", &file_url)
        .await
        .unwrap();
    store
        .connect_service(store_instance_id("file-ref"))
        .await
        .unwrap();

    assert_eq!(result.total_endpoints, 1);
    assert_eq!(result.component_types.resource_templates, 1);
    let component = &result.components[0];
    assert_eq!(component.name, "getItemByLocalFileRef");
    assert_eq!(
        component.input_schema["properties"]["id"],
        serde_json::json!({
            "type": "string",
            "description": "local file item id",
            "x_mcpstore_parameter_in": "path"
        })
    );

    let call_result = store
        .read_resource(
            store_instance_id("file-ref"),
            "openapi://file-ref/getItemByLocalFileRef/sku-1",
        )
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(
            call_result["contents"][0]["text"].as_str().unwrap()
        )
        .unwrap()["sku"],
        serde_json::json!("sku-1")
    );

    let path_store = MCPStore::setup_with_options(StoreOptions {
        config_path: None,
        store: Some(JsonStoreConfig::memory()),
        namespace: Some(format!("openapi-path-ref-{}", uuid::Uuid::new_v4())),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();
    let path_result = path_store
        .import_openapi_service("path-ref", &spec_path.to_string_lossy())
        .await
        .unwrap();
    assert_eq!(path_result.components[0].name, "getItemByLocalFileRef");
    assert_eq!(
        path_result.components[0].input_schema["properties"]["id"]["description"],
        serde_json::json!("local file item id")
    );

    let _ = std::fs::remove_dir_all(fixture_dir);
}

#[tokio::test]
async fn openapi_bundle_caches_file_ref_documents_with_fingerprint() {
    let base_url = spawn_openapi_http_fixture().await;
    let fixture_dir = std::env::temp_dir().join(format!(
        "mcpstore-openapi-file-cache-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(fixture_dir.join("components")).unwrap();
    let spec_path = fixture_dir.join("openapi.yaml");
    let components_path = fixture_dir.join("components").join("shared.yaml");
    std::fs::write(
        &components_path,
        r#"components:
  schemas:
    ItemId:
      type: string
      description: local file item id
    Item:
      type: object
      properties:
        sku:
          $ref: '#/components/schemas/ItemId'
"#,
    )
    .unwrap();
    std::fs::write(
        &spec_path,
        format!(
            r#"openapi: 3.0.0
info:
  title: Local File Cache Refs
  version: '2026.1'
servers:
  - url: {base_url}
paths:
  /items/{{id}}:
    get:
      operationId: getItemByCachedLocalFileRef
      responses:
        '200':
          description: ok
          content:
            application/json:
              schema:
                $ref: components/shared.yaml#/components/schemas/Item
"#
        ),
    )
    .unwrap();

    let file_url = reqwest::Url::from_file_path(&spec_path)
        .unwrap()
        .to_string();
    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: None,
        store: Some(JsonStoreConfig::memory()),
        namespace: Some(format!(
            "openapi-file-ref-document-cache-{}",
            uuid::Uuid::new_v4()
        )),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();

    let first_artifact = store.bundle_openapi_artifact(&file_url).await.unwrap();
    let first_description = &first_artifact.bundle["paths"]["/items/{id}"]["get"]["responses"]
        ["200"]["content"]["application/json"]["schema"]["properties"]["sku"]["description"];
    assert_eq!(first_description, &serde_json::json!("local file item id"));

    let states = store
        .kv()
        .get_all_states_async("openapi_ref_documents")
        .await
        .unwrap();
    assert_eq!(states.len(), 1);
    let cached = states.values().next().unwrap();
    assert_eq!(cached["cache_version"], serde_json::json!(1));
    assert_eq!(cached["source"], serde_json::json!("file"));
    assert!(cached["url"].as_str().unwrap().starts_with("file://"));
    assert!(cached["content_hash"]
        .as_str()
        .unwrap()
        .starts_with("blake3:"));
    assert!(cached["content_length"].as_u64().unwrap() > 0);
    assert!(cached["file_size"].as_u64().unwrap() > 0);
    assert!(cached["file_modified_unix_millis"].as_i64().unwrap() > 0);
    let first_hash = cached["content_hash"].as_str().unwrap().to_string();

    std::fs::write(
        &components_path,
        r#"components:
  schemas:
    ItemId:
      type: string
      description: updated local file item id after cache invalidation
    Item:
      type: object
      properties:
        sku:
          $ref: '#/components/schemas/ItemId'
"#,
    )
    .unwrap();

    let second_artifact = store.bundle_openapi_artifact(&file_url).await.unwrap();
    let second_description = &second_artifact.bundle["paths"]["/items/{id}"]["get"]["responses"]
        ["200"]["content"]["application/json"]["schema"]["properties"]["sku"]["description"];
    assert_eq!(
        second_description,
        &serde_json::json!("updated local file item id after cache invalidation")
    );
    let updated_states = store
        .kv()
        .get_all_states_async("openapi_ref_documents")
        .await
        .unwrap();
    let updated_cached = updated_states.values().next().unwrap();
    assert_ne!(
        updated_cached["content_hash"],
        serde_json::json!(first_hash)
    );

    let _ = std::fs::remove_dir_all(fixture_dir);
}

#[tokio::test]
async fn openapi_bundle_spec_returns_external_refs_without_importing() {
    let (base_url, components_requests) = spawn_openapi_spec_ref_fixture().await;
    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: None,
        store: Some(JsonStoreConfig::memory()),
        namespace: Some(format!("openapi-bundle-{}", uuid::Uuid::new_v4())),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();

    let bundled = store
        .bundle_openapi_spec(&format!("{base_url}/openapi.json"))
        .await
        .unwrap();

    assert_eq!(bundled["info"]["title"], serde_json::json!("External Refs"));
    assert_eq!(
        bundled["paths"]["/items/{id}"]["parameters"][0]["schema"],
        serde_json::json!({
            "type": "string",
            "description": "external item id"
        })
    );
    assert_eq!(
        bundled["paths"]["/items/{id}"]["get"]["responses"]["200"]["content"]["application/json"]
            ["schema"]["properties"]["id"],
        serde_json::json!({
            "type": "string",
            "description": "external item id"
        })
    );
    assert_eq!(components_requests.load(Ordering::SeqCst), 1);
    assert!(store.list_openapi_imports().await.unwrap().is_empty());
}

#[tokio::test]
async fn openapi_bundle_artifact_reports_dependencies_without_importing() {
    let (base_url, components_requests) = spawn_openapi_spec_ref_fixture().await;
    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: None,
        store: Some(JsonStoreConfig::memory()),
        namespace: Some(format!("openapi-bundle-artifact-{}", uuid::Uuid::new_v4())),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();

    let root_url = format!("{base_url}/openapi.json");
    let artifact = store.bundle_openapi_artifact(&root_url).await.unwrap();

    assert_eq!(artifact.spec_url, root_url);
    assert_eq!(
        artifact.bundle["info"]["title"],
        serde_json::json!("External Refs")
    );
    assert!(artifact.diagnostics.is_empty());
    assert!(artifact
        .documents
        .iter()
        .any(|document| document.url == root_url && document.role == "root"));
    assert!(artifact.documents.iter().any(|document| {
        document.url == format!("{base_url}/components.json") && document.role == "external"
    }));
    for document in &artifact.documents {
        assert!(document.content_hash.starts_with("blake3:"));
        assert!(document.content_length > 0);
    }
    assert!(artifact.dependencies.iter().any(|dependency| {
        dependency.source_document == root_url
            && dependency.source_ref == "components.json#/components/parameters/ItemId"
            && dependency.target_document == format!("{base_url}/components.json")
            && dependency.pointer.as_deref() == Some("/components/parameters/ItemId")
    }));
    assert_eq!(components_requests.load(Ordering::SeqCst), 1);
    assert!(store.list_openapi_imports().await.unwrap().is_empty());
}

#[tokio::test]
async fn openapi_bundle_writes_external_ref_document_cache() {
    let (base_url, components_requests) = spawn_openapi_spec_ref_fixture().await;
    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: None,
        store: Some(JsonStoreConfig::memory()),
        namespace: Some(format!(
            "openapi-ref-document-cache-{}",
            uuid::Uuid::new_v4()
        )),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();

    let root_url = format!("{base_url}/openapi.json");
    let artifact = store.bundle_openapi_artifact(&root_url).await.unwrap();

    assert_eq!(components_requests.load(Ordering::SeqCst), 1);
    assert!(artifact.documents.iter().any(|document| {
        document.url == format!("{base_url}/components.json") && document.role == "external"
    }));
    let states = store
        .kv()
        .get_all_states_async("openapi_ref_documents")
        .await
        .unwrap();
    assert_eq!(states.len(), 1);
    let cached = states.values().next().unwrap();
    assert_eq!(cached["cache_version"], serde_json::json!(1));
    assert_eq!(cached["url"], format!("{base_url}/components.json"));
    assert_eq!(cached["source"], serde_json::json!("http"));
    assert!(cached["content_hash"]
        .as_str()
        .unwrap()
        .starts_with("blake3:"));
    assert!(cached["content_length"].as_u64().unwrap() > 0);
    assert!(cached["expires_at"].as_i64().unwrap() > cached["fetched_at"].as_i64().unwrap());
    assert_eq!(
        cached["document"]["components"]["schemas"]["ItemId"]["description"],
        serde_json::json!("external item id")
    );

    let second_artifact = store.bundle_openapi_artifact(&root_url).await.unwrap();
    assert_eq!(components_requests.load(Ordering::SeqCst), 1);
    assert!(second_artifact.documents.iter().any(|document| {
        document.url == format!("{base_url}/components.json") && document.role == "external"
    }));
    assert!(store.list_openapi_imports().await.unwrap().is_empty());
}

#[tokio::test]
async fn openapi_bundle_ref_cache_policy_sets_ttl() {
    let (base_url, _components_requests) = spawn_openapi_spec_ref_fixture().await;
    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: None,
        store: Some(JsonStoreConfig::memory()),
        namespace: Some(format!("openapi-ref-cache-policy-{}", uuid::Uuid::new_v4())),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();

    let root_url = format!("{base_url}/openapi.json");
    store
        .bundle_openapi_artifact_with_options(
            &root_url,
            crate::openapi::OpenApiBundleOptions {
                ref_cache: crate::openapi::OpenApiRefCachePolicy {
                    enabled: true,
                    ttl_seconds: 42,
                },
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let states = store
        .kv()
        .get_all_states_async("openapi_ref_documents")
        .await
        .unwrap();
    assert_eq!(states.len(), 1);
    let cached = states.values().next().unwrap();
    assert_eq!(cached["ttl_seconds"], serde_json::json!(42));
    assert_eq!(
        cached["expires_at"].as_i64().unwrap() - cached["fetched_at"].as_i64().unwrap(),
        42
    );
}

#[tokio::test]
async fn openapi_bundle_ref_cache_policy_can_disable_shared_cache() {
    let (base_url, components_requests) = spawn_openapi_spec_ref_fixture().await;
    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: None,
        store: Some(JsonStoreConfig::memory()),
        namespace: Some(format!(
            "openapi-ref-cache-disabled-{}",
            uuid::Uuid::new_v4()
        )),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();
    let options = crate::openapi::OpenApiBundleOptions {
        ref_cache: crate::openapi::OpenApiRefCachePolicy {
            enabled: false,
            ttl_seconds: 300,
        },
        ..Default::default()
    };

    let root_url = format!("{base_url}/openapi.json");
    store
        .bundle_openapi_artifact_with_options(&root_url, options.clone())
        .await
        .unwrap();
    store
        .bundle_openapi_artifact_with_options(&root_url, options)
        .await
        .unwrap();

    assert_eq!(components_requests.load(Ordering::SeqCst), 2);
    let states = store
        .kv()
        .get_all_states_async("openapi_ref_documents")
        .await
        .unwrap();
    assert!(states.is_empty());
}

#[tokio::test]
async fn openapi_bundle_revalidates_expired_http_ref_cache_with_etag() {
    let (base_url, components_requests, conditional_requests) =
        spawn_openapi_conditional_ref_fixture().await;
    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: None,
        store: Some(JsonStoreConfig::memory()),
        namespace: Some(format!(
            "openapi-ref-document-revalidate-{}",
            uuid::Uuid::new_v4()
        )),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();
    let root_url = format!("{base_url}/openapi.json");

    let first_artifact = store.bundle_openapi_artifact(&root_url).await.unwrap();
    assert_eq!(components_requests.load(Ordering::SeqCst), 1);
    assert_eq!(conditional_requests.load(Ordering::SeqCst), 0);
    assert_eq!(
        first_artifact.bundle["paths"]["/items/{id}"]["get"]["responses"]["200"]["content"]
            ["application/json"]["schema"]["properties"]["id"]["description"],
        serde_json::json!("conditional external item id")
    );

    let states = store
        .kv()
        .get_all_states_async("openapi_ref_documents")
        .await
        .unwrap();
    assert_eq!(states.len(), 1);
    let (cache_key, cached) = states.into_iter().next().unwrap();
    assert_eq!(cached["etag"], serde_json::json!("\"components-v1\""));
    assert_eq!(
        cached["last_modified"],
        serde_json::json!("Tue, 01 Jan 2030 00:00:00 GMT")
    );
    let original_expires_at = cached["expires_at"].as_i64().unwrap();
    let mut expired = cached.as_object().unwrap().clone();
    expired.insert(
        "expires_at".to_string(),
        serde_json::json!(chrono::Utc::now().timestamp() - 1),
    );
    store
        .kv()
        .put_state(
            "openapi_ref_documents",
            &cache_key,
            serde_json::Value::Object(expired),
        )
        .await
        .unwrap();

    let second_artifact = store.bundle_openapi_artifact(&root_url).await.unwrap();
    assert_eq!(components_requests.load(Ordering::SeqCst), 2);
    assert_eq!(conditional_requests.load(Ordering::SeqCst), 1);
    assert_eq!(
        second_artifact.bundle["paths"]["/items/{id}"]["get"]["responses"]["200"]["content"]
            ["application/json"]["schema"]["properties"]["id"]["description"],
        serde_json::json!("conditional external item id")
    );
    let refreshed = store
        .kv()
        .get_state("openapi_ref_documents", &cache_key)
        .await
        .unwrap()
        .unwrap();
    assert!(refreshed["expires_at"].as_i64().unwrap() >= original_expires_at);
    assert_eq!(refreshed["etag"], serde_json::json!("\"components-v1\""));
}

#[tokio::test]
async fn redis_backend_reuses_openapi_ref_document_cache_between_store_instances_when_available() {
    let Ok(redis_url) = std::env::var("MCPSTORE_TEST_REDIS_URL") else {
        return;
    };
    let (base_url, components_requests) = spawn_openapi_spec_ref_fixture().await;
    let namespace = format!("openapi-ref-document-cache-{}", uuid::Uuid::new_v4());
    let first = MCPStore::setup_with_options(StoreOptions {
        config_path: None,
        store: Some(JsonStoreConfig::redis(&redis_url)),
        namespace: Some(namespace.clone()),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();
    let second = MCPStore::setup_with_options(StoreOptions {
        config_path: None,
        store: Some(JsonStoreConfig::redis(&redis_url)),
        namespace: Some(namespace),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();
    let root_url = format!("{base_url}/openapi.json");

    let first_artifact = first.bundle_openapi_artifact(&root_url).await.unwrap();
    assert_eq!(components_requests.load(Ordering::SeqCst), 1);
    assert!(first_artifact.documents.iter().any(|document| {
        document.url == format!("{base_url}/components.json") && document.role == "external"
    }));

    let second_artifact = second.bundle_openapi_artifact(&root_url).await.unwrap();
    assert_eq!(components_requests.load(Ordering::SeqCst), 1);
    assert!(second_artifact.documents.iter().any(|document| {
        document.url == format!("{base_url}/components.json") && document.role == "external"
    }));
}

#[tokio::test]
async fn openapi_import_parses_yaml_from_url() {
    let base_url = spawn_openapi_yaml_fixture().await;
    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: None,
        store: Some(JsonStoreConfig::memory()),
        namespace: Some(format!("openapi-yaml-url-{}", uuid::Uuid::new_v4())),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();

    let result = store
        .import_openapi_service("yaml", &format!("{base_url}/openapi.yaml"))
        .await
        .unwrap();
    store
        .connect_service(store_instance_id("yaml"))
        .await
        .unwrap();

    assert_eq!(result.spec_info.title.as_deref(), Some("YAML Inventory"));
    assert_eq!(result.component_types.resources, 1);
    let call_result = store
        .read_resource(store_instance_id("yaml"), "openapi://yaml/listYamlItems")
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(
            call_result["contents"][0]["text"].as_str().unwrap()
        )
        .unwrap()["items"][0],
        serde_json::json!("yaml")
    );
}

#[tokio::test]
async fn openapi_import_parses_yaml_spec_text() {
    let base_url = spawn_openapi_yaml_fixture().await;
    let spec_text = format!(
        r#"openapi: 3.0.0
info:
  title: YAML Text Inventory
  version: '2026.1'
servers:
  - url: {base_url}
paths:
  /items:
    get:
      operationId: listYamlTextItems
      responses:
        '200':
          description: ok
          content:
            application/json:
              schema:
                type: object
"#
    );
    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: None,
        store: Some(JsonStoreConfig::memory()),
        namespace: Some(format!("openapi-yaml-text-{}", uuid::Uuid::new_v4())),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();

    let result = store
        .import_openapi_service_from_spec_text("yaml-text", "memory://yaml-text", &spec_text)
        .await
        .unwrap();
    store
        .connect_service(store_instance_id("yaml-text"))
        .await
        .unwrap();

    assert_eq!(
        result.spec_info.title.as_deref(),
        Some("YAML Text Inventory")
    );
    assert_eq!(result.component_types.resources, 1);
    let call_result = store
        .read_resource(
            store_instance_id("yaml-text"),
            "openapi://yaml-text/listYamlTextItems",
        )
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(
            call_result["contents"][0]["text"].as_str().unwrap()
        )
        .unwrap()["items"][0],
        serde_json::json!("yaml")
    );
}

#[tokio::test]
async fn openapi_tool_http_error_returns_tool_error_without_marking_service_failed() {
    let base_url = spawn_openapi_http_fixture().await;
    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: None,
        store: Some(JsonStoreConfig::memory()),
        namespace: Some(format!("openapi-http-error-{}", uuid::Uuid::new_v4())),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();
    let spec = serde_json::json!({
        "openapi": "3.0.0",
        "info": { "title": "Inventory", "version": "2026.1" },
        "servers": [{ "url": base_url }],
        "paths": {
            "/items/reject": {
                "post": { "operationId": "rejectItem", "requestBody": { "required": true } }
            }
        }
    });

    store
        .import_openapi_service_from_spec("inventory", "memory://inventory", spec)
        .await
        .unwrap();
    store
        .connect_service(store_instance_id("inventory"))
        .await
        .unwrap();

    let instance_id = store_instance_id("inventory");
    let execution = store
        .start_tool_execution(
            instance_id,
            "rejectItem",
            serde_json::json!({"body": {"sku": "sku-1"}}),
            None,
            crate::transport::McpExecutionOptions::default(),
        )
        .await
        .unwrap();
    assert_eq!(execution.instance_id(), instance_id);
    assert!(!execution.supports_cancellation());
    assert!(execution.request_id().is_none());
    let crate::transport::McpToolExecution::Immediate {
        result: call_result,
    } = execution.wait().await.unwrap()
    else {
        panic!("OpenAPI execution must complete immediately");
    };
    assert!(call_result.is_error);
    let crate::transport::ContentItem::Text { text, .. } = &call_result.content[0] else {
        panic!("expected text content");
    };
    let payload = serde_json::from_str::<serde_json::Value>(text).unwrap();
    assert_eq!(payload["status"], serde_json::json!(404));
    assert!(payload["body"]["error"]
        .as_str()
        .unwrap()
        .contains("POST /items/reject"));
    let completed = store
        .event_history(10)
        .await
        .into_iter()
        .find(|event| event.event_type == "TOOL_CALL_COMPLETED")
        .expect("OpenAPI execution must publish the existing completion event");
    assert_eq!(
        completed.payload["instance_id"],
        serde_json::json!(instance_id)
    );
    assert_eq!(completed.payload["status"], serde_json::json!("error"));

    let service = store
        .find_instance(store_instance_id("inventory"))
        .await
        .unwrap();
    let state = store
        .kernel
        .control
        .state
        .get(service.instance_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(state.phase, crate::state::RuntimePhase::Running);
    assert_eq!(state.failure, None);
}

#[tokio::test]
async fn openapi_runtime_honors_import_timeout() {
    let base_url = spawn_openapi_slow_http_fixture().await;
    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: None,
        store: Some(JsonStoreConfig::memory()),
        namespace: Some(format!("openapi-timeout-{}", uuid::Uuid::new_v4())),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();
    let spec = serde_json::json!({
        "openapi": "3.0.0",
        "info": { "title": "Slow", "version": "1.0" },
        "servers": [{ "url": base_url }],
        "paths": {
            "/slow": {
                "post": { "operationId": "createSlowItem", "requestBody": { "required": true } }
            }
        }
    });

    store
        .import_openapi_service_from_spec_with_options(
            "slow",
            "memory://slow",
            spec,
            crate::openapi::OpenApiImportOptions {
                timeout_millis: 50,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    store
        .connect_service(store_instance_id("slow"))
        .await
        .unwrap();

    let started_at = Instant::now();
    let err = store
        .call_tool(
            store_instance_id("slow"),
            "createSlowItem",
            serde_json::json!({"body": {"sku": "sku-1"}}),
        )
        .await
        .unwrap_err()
        .to_string();

    assert!(err.contains("OpenAPI request failed"), "{err}");
    assert!(started_at.elapsed() < Duration::from_millis(200), "{err}");
}

#[tokio::test]
async fn openapi_import_honors_fetch_timeout() {
    let base_url = spawn_openapi_slow_http_fixture().await;
    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: None,
        store: Some(JsonStoreConfig::memory()),
        namespace: Some(format!("openapi-fetch-timeout-{}", uuid::Uuid::new_v4())),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();

    let started_at = Instant::now();
    let err = store
        .import_openapi_service_with_options(
            "slow-import",
            &format!("{base_url}/openapi.json"),
            crate::openapi::OpenApiImportOptions {
                fetch_timeout_millis: 50,
                ..Default::default()
            },
        )
        .await
        .unwrap_err()
        .to_string();

    assert!(err.contains("OpenAPI spec fetch failed"), "{err}");
    assert!(started_at.elapsed() < Duration::from_millis(200), "{err}");
}

#[tokio::test]
async fn openapi_bundle_honors_fetch_timeout() {
    let base_url = spawn_openapi_slow_http_fixture().await;
    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: None,
        store: Some(JsonStoreConfig::memory()),
        namespace: Some(format!("openapi-bundle-timeout-{}", uuid::Uuid::new_v4())),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();

    let started_at = Instant::now();
    let err = store
        .bundle_openapi_artifact_with_options(
            &format!("{base_url}/openapi.json"),
            crate::openapi::OpenApiBundleOptions {
                timeout_millis: 50,
                ..Default::default()
            },
        )
        .await
        .unwrap_err()
        .to_string();

    assert!(err.contains("OpenAPI spec fetch failed"), "{err}");
    assert!(started_at.elapsed() < Duration::from_millis(200), "{err}");
}

#[tokio::test]
async fn openapi_resources_preserve_response_mime_type() {
    let base_url = spawn_openapi_http_fixture().await;
    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: None,
        store: Some(JsonStoreConfig::memory()),
        namespace: Some(format!("openapi-response-mime-{}", uuid::Uuid::new_v4())),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();
    let spec = serde_json::json!({
        "openapi": "3.0.0",
        "info": { "title": "Inventory", "version": "2026.1" },
        "servers": [{ "url": base_url }],
        "paths": {
            "/plain": {
                "get": {
                    "operationId": "getPlainInventory",
                    "responses": {
                        "200": {
                            "description": "Plain response",
                            "content": { "text/plain": { "schema": { "type": "string" } } }
                        }
                    }
                }
            },
            "/items": {
                "get": {
                    "operationId": "listItems",
                    "responses": {
                        "200": {
                            "description": "JSON response",
                            "content": { "application/json": { "schema": { "type": "object" } } }
                        }
                    }
                }
            }
        }
    });

    store
        .import_openapi_service_from_spec("inventory", "memory://inventory", spec)
        .await
        .unwrap();
    store
        .connect_service(store_instance_id("inventory"))
        .await
        .unwrap();

    let resources = store
        .list_resources(store_instance_id("inventory"))
        .await
        .unwrap();
    let plain = resources
        .iter()
        .find(|resource| resource.name == "getPlainInventory")
        .unwrap();
    assert_eq!(plain.mime_type.as_deref(), Some("text/plain"));

    let resource = store
        .read_resource(
            store_instance_id("inventory"),
            "openapi://inventory/getPlainInventory",
        )
        .await
        .unwrap();
    assert_eq!(
        resource["contents"][0]["mimeType"],
        serde_json::json!("text/plain")
    );
    assert_eq!(
        resource["contents"][0]["text"],
        serde_json::json!("plain inventory")
    );

    let json_resource = store
        .read_resource(
            store_instance_id("inventory"),
            "openapi://inventory/listItems",
        )
        .await
        .unwrap();
    assert_eq!(
        json_resource["contents"][0]["mimeType"],
        serde_json::json!("application/json")
    );
}

#[tokio::test]
async fn openapi_json_responses_filter_write_only_fields() {
    let base_url = spawn_openapi_http_fixture().await;
    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: None,
        store: Some(JsonStoreConfig::memory()),
        namespace: Some(format!(
            "openapi-response-write-only-{}",
            uuid::Uuid::new_v4()
        )),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();
    let profile_schema = serde_json::json!({
        "type": "object",
        "properties": {
            "id": { "type": "string", "readOnly": true },
            "username": { "type": "string" },
            "password": { "type": "string", "writeOnly": true },
            "tokens": { "type": "array", "items": { "type": "string", "writeOnly": true } },
            "metadata": {
                "type": "object",
                "properties": {
                    "public": { "type": "string" },
                    "secret": { "type": "string", "writeOnly": true }
                }
            }
        }
    });
    let spec = serde_json::json!({
        "openapi": "3.0.0",
        "info": { "title": "Profiles", "version": "2026.1" },
        "servers": [{ "url": base_url }],
        "paths": {
            "/profile": {
                "get": {
                    "operationId": "getProfile",
                    "responses": {
                        "200": {
                            "description": "Profile response",
                            "content": { "application/json": { "schema": profile_schema.clone() } }
                        }
                    }
                },
                "post": {
                    "operationId": "createProfile",
                    "requestBody": { "content": { "application/json": { "schema": { "type": "object" } } } },
                    "responses": {
                        "200": {
                            "description": "Profile response",
                            "content": { "application/json": { "schema": profile_schema } }
                        }
                    }
                }
            }
        }
    });

    store
        .import_openapi_service_from_spec("profiles", "memory://profiles", spec)
        .await
        .unwrap();
    store
        .connect_service(store_instance_id("profiles"))
        .await
        .unwrap();

    let call_result = store
        .call_tool(
            store_instance_id("profiles"),
            "createProfile",
            serde_json::json!({ "body": { "username": "alice" } }),
        )
        .await
        .unwrap();
    let crate::transport::ContentItem::Text { text, .. } = &call_result.content[0] else {
        panic!("expected text content");
    };
    let body = serde_json::from_str::<serde_json::Value>(text).unwrap();
    assert_eq!(body["id"], serde_json::json!("profile-1"));
    assert_eq!(body["username"], serde_json::json!("alice"));
    assert!(body.get("password").is_none());
    assert_eq!(body["tokens"], serde_json::json!([]));
    assert_eq!(body["metadata"], serde_json::json!({ "public": "visible" }));

    let resource = store
        .read_resource(
            store_instance_id("profiles"),
            "openapi://profiles/getProfile",
        )
        .await
        .unwrap();
    let body = serde_json::from_str::<serde_json::Value>(
        resource["contents"][0]["text"].as_str().unwrap(),
    )
    .unwrap();
    assert_eq!(body["id"], serde_json::json!("profile-1"));
    assert_eq!(body["username"], serde_json::json!("alice"));
    assert!(body.get("password").is_none());
    assert_eq!(body["tokens"], serde_json::json!([]));
    assert_eq!(body["metadata"], serde_json::json!({ "public": "visible" }));
}

#[tokio::test]
async fn openapi_json_responses_validate_declared_schema() {
    let base_url = spawn_openapi_http_fixture().await;
    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: None,
        store: Some(JsonStoreConfig::memory()),
        namespace: Some(format!("openapi-response-schema-{}", uuid::Uuid::new_v4())),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();
    let profile_schema = serde_json::json!({
        "type": "object",
        "required": ["id", "username", "metadata"],
        "properties": {
            "id": { "type": "string" },
            "username": { "type": "string", "minLength": 1 },
            "metadata": {
                "type": "object",
                "required": ["public"],
                "properties": { "public": { "type": "string" } },
                "additionalProperties": false
            },
            "tags": { "type": "array", "minItems": 1, "items": { "type": "string" } }
        }
    });
    let spec = serde_json::json!({
        "openapi": "3.0.0",
        "info": { "title": "Invalid Profiles", "version": "2026.1" },
        "servers": [{ "url": base_url }],
        "paths": {
            "/invalid-profile": {
                "get": {
                    "operationId": "getInvalidProfile",
                    "responses": {
                        "200": {
                            "description": "Invalid profile response",
                            "content": { "application/json": { "schema": profile_schema.clone() } }
                        }
                    }
                },
                "post": {
                    "operationId": "createInvalidProfile",
                    "requestBody": { "content": { "application/json": { "schema": { "type": "object" } } } },
                    "responses": {
                        "200": {
                            "description": "Invalid profile response",
                            "content": { "application/json": { "schema": profile_schema } }
                        }
                    }
                }
            }
        }
    });

    store
        .import_openapi_service_from_spec("invalid-profiles", "memory://invalid-profiles", spec)
        .await
        .unwrap();
    store
        .connect_service(store_instance_id("invalid-profiles"))
        .await
        .unwrap();

    let tool_error = store
        .call_tool(
            store_instance_id("invalid-profiles"),
            "createInvalidProfile",
            serde_json::json!({ "body": {} }),
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(tool_error.contains("Invalid OpenAPI response for createInvalidProfile"));
    assert!(tool_error.contains("response.id must be a string"));
    assert!(tool_error.contains("response.username is required"));
    assert!(tool_error.contains("response.metadata.public is required"));
    assert!(tool_error.contains("response.tags must contain at least 1 item(s)"));

    let resource_error = store
        .read_resource(
            store_instance_id("invalid-profiles"),
            "openapi://invalid-profiles/getInvalidProfile",
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(resource_error.contains("Invalid OpenAPI response for getInvalidProfile"));
    assert!(resource_error.contains("response.id must be a string"));
}

#[tokio::test]
async fn openapi_runtime_sends_accept_for_supported_response_media_types() {
    let base_url = spawn_openapi_http_fixture().await;
    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: None,
        store: Some(JsonStoreConfig::memory()),
        namespace: Some(format!("openapi-response-accept-{}", uuid::Uuid::new_v4())),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();
    let spec = serde_json::json!({
        "openapi": "3.0.0",
        "info": { "title": "Negotiated", "version": "2026.1" },
        "servers": [{ "url": base_url }],
        "paths": {
            "/negotiated": {
                "get": {
                    "operationId": "getNegotiatedInventory",
                    "responses": {
                        "200": {
                            "description": "Negotiated response",
                            "content": {
                                "image/png": { "schema": { "type": "string", "format": "binary" } },
                                "application/json": { "schema": { "type": "object" } },
                                "text/plain": { "schema": { "type": "string" } }
                            }
                        }
                    }
                }
            }
        }
    });

    store
        .import_openapi_service_from_spec("negotiated", "memory://negotiated", spec)
        .await
        .unwrap();
    store
        .connect_service(store_instance_id("negotiated"))
        .await
        .unwrap();

    let resources = store
        .list_resources(store_instance_id("negotiated"))
        .await
        .unwrap();
    assert_eq!(resources[0].mime_type.as_deref(), Some("application/json"));

    let resource = store
        .read_resource(
            store_instance_id("negotiated"),
            "openapi://negotiated/getNegotiatedInventory",
        )
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(
            resource["contents"][0]["text"].as_str().unwrap()
        )
        .unwrap()["received"],
        serde_json::json!("accept")
    );
}

#[tokio::test]
async fn openapi_tool_returns_image_content_for_binary_image_response() {
    let base_url = spawn_openapi_http_fixture().await;
    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: None,
        store: Some(JsonStoreConfig::memory()),
        namespace: Some(format!("openapi-image-response-{}", uuid::Uuid::new_v4())),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();
    let spec = serde_json::json!({
        "openapi": "3.0.0",
        "info": { "title": "Images", "version": "2026.1" },
        "servers": [{ "url": base_url }],
        "paths": {
            "/image": {
                "post": {
                    "operationId": "renderImage",
                    "responses": {
                        "200": {
                            "description": "PNG response",
                            "content": { "image/png": { "schema": { "type": "string", "format": "binary" } } }
                        }
                    }
                }
            }
        }
    });

    store
        .import_openapi_service_from_spec("images", "memory://images", spec)
        .await
        .unwrap();
    store
        .connect_service(store_instance_id("images"))
        .await
        .unwrap();

    let call_result = store
        .call_tool(
            store_instance_id("images"),
            "renderImage",
            serde_json::json!({}),
        )
        .await
        .unwrap();
    assert!(!call_result.is_error);
    let crate::transport::ContentItem::Image {
        data, mime_type, ..
    } = &call_result.content[0]
    else {
        panic!("expected image content");
    };
    assert_eq!(mime_type, "image/png");
    assert_eq!(
        data,
        &base64::engine::general_purpose::STANDARD.encode("png-bytes")
    );
}

#[tokio::test]
async fn openapi_resource_returns_blob_for_binary_response() {
    let base_url = spawn_openapi_http_fixture().await;
    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: None,
        store: Some(JsonStoreConfig::memory()),
        namespace: Some(format!("openapi-blob-response-{}", uuid::Uuid::new_v4())),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();
    let spec = serde_json::json!({
        "openapi": "3.0.0",
        "info": { "title": "Documents", "version": "2026.1" },
        "servers": [{ "url": base_url }],
        "paths": {
            "/document": {
                "get": {
                    "operationId": "getDocument",
                    "responses": {
                        "200": {
                            "description": "PDF response",
                            "content": { "application/pdf": { "schema": { "type": "string", "format": "binary" } } }
                        }
                    }
                }
            }
        }
    });

    store
        .import_openapi_service_from_spec("documents", "memory://documents", spec)
        .await
        .unwrap();
    store
        .connect_service(store_instance_id("documents"))
        .await
        .unwrap();

    let resources = store
        .list_resources(store_instance_id("documents"))
        .await
        .unwrap();
    assert_eq!(resources[0].mime_type.as_deref(), Some("application/pdf"));

    let resource = store
        .read_resource(
            store_instance_id("documents"),
            "openapi://documents/getDocument",
        )
        .await
        .unwrap();
    assert_eq!(
        resource["contents"][0]["mimeType"],
        serde_json::json!("application/pdf")
    );
    assert_eq!(
        resource["contents"][0]["blob"],
        serde_json::json!(base64::engine::general_purpose::STANDARD.encode("%PDF fixture"))
    );
    assert!(resource["contents"][0].get("text").is_none());
}

#[tokio::test]
async fn openapi_tools_support_common_request_body_media_types() {
    let base_url = spawn_openapi_http_fixture().await;
    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: None,
        store: Some(JsonStoreConfig::memory()),
        namespace: Some(format!("openapi-body-media-{}", uuid::Uuid::new_v4())),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();
    let spec = serde_json::json!({
        "openapi": "3.0.0",
        "info": { "title": "Forms", "version": "2026.1" },
        "servers": [{ "url": base_url }],
        "paths": {
            "/forms/urlencoded": {
                "post": {
                    "operationId": "submitUrlencoded",
                    "requestBody": {
                        "required": true,
                        "content": {
                            "application/x-www-form-urlencoded": {
                                "schema": { "type": "object", "properties": { "name": { "type": "string" } } }
                            }
                        }
                    }
                }
            },
            "/forms/multipart": {
                "post": {
                    "operationId": "submitMultipart",
                    "requestBody": {
                        "required": true,
                        "content": {
                            "multipart/form-data": {
                                "schema": { "type": "object", "properties": { "name": { "type": "string" } } }
                            }
                        }
                    }
                }
            },
            "/forms/text": {
                "post": {
                    "operationId": "submitText",
                    "requestBody": {
                        "required": true,
                        "content": {
                            "text/plain": { "schema": { "type": "string" } }
                        }
                    }
                }
            },
            "/forms/file": {
                "post": {
                    "operationId": "submitFile",
                    "requestBody": {
                        "required": true,
                        "content": {
                            "multipart/form-data": {
                                "schema": {
                                    "type": "object",
                                    "properties": { "file": { "type": "string", "format": "binary" } }
                                }
                            }
                        }
                    }
                }
            },
            "/forms/files": {
                "post": {
                    "operationId": "submitFiles",
                    "requestBody": {
                        "required": true,
                        "content": {
                            "multipart/form-data": {
                                "schema": {
                                    "type": "object",
                                    "properties": {
                                        "files": {
                                            "type": "array",
                                            "items": { "type": "string", "format": "binary" }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    });

    store
        .import_openapi_service_from_spec("forms", "memory://forms", spec)
        .await
        .unwrap();
    store
        .connect_service(store_instance_id("forms"))
        .await
        .unwrap();

    let tools = store.list_tools(store_instance_id("forms")).await.unwrap();
    let submit_files = tools
        .iter()
        .find(|tool| tool.name == "submitFiles")
        .unwrap();
    assert_eq!(
        submit_files.input_schema["properties"]["body"]["properties"]["files"]["type"],
        serde_json::json!("array")
    );
    assert_eq!(
        submit_files.input_schema["properties"]["body"]["properties"]["files"]["items"]
            ["x_mcpstore_file"],
        serde_json::json!(true)
    );

    for (tool_name, body, expected) in [
        (
            "submitUrlencoded",
            serde_json::json!({"name": "apple"}),
            "urlencoded",
        ),
        (
            "submitMultipart",
            serde_json::json!({"name": "apple"}),
            "multipart",
        ),
        ("submitText", serde_json::json!("plain-body"), "text"),
    ] {
        let call_result = store
            .call_tool(
                store_instance_id("forms"),
                tool_name,
                serde_json::json!({"body": body}),
            )
            .await
            .unwrap();
        assert!(!call_result.is_error);
        let crate::transport::ContentItem::Text { text, .. } = &call_result.content[0] else {
            panic!("expected text content");
        };
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(text).unwrap()["received"],
            serde_json::json!(expected)
        );
    }

    let file_path = write_temp_file("apple-bytes");
    for file in [
        serde_json::json!({
            "bytes": base64::engine::general_purpose::STANDARD.encode("apple-bytes"),
            "filename": "apple.txt",
            "mimeType": "text/plain"
        }),
        serde_json::json!({
            "path": file_path.clone(),
            "filename": "apple.txt",
            "mimeType": "text/plain"
        }),
    ] {
        let call_result = store
            .call_tool(
                store_instance_id("forms"),
                "submitFile",
                serde_json::json!({"body": {"file": file}}),
            )
            .await
            .unwrap();
        assert!(!call_result.is_error);
        let crate::transport::ContentItem::Text { text, .. } = &call_result.content[0] else {
            panic!("expected text content");
        };
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(text).unwrap()["received"],
            serde_json::json!("file")
        );
    }
    std::fs::remove_file(file_path).ok();

    let call_result = store
        .call_tool(
            store_instance_id("forms"),
            "submitFiles",
            serde_json::json!({"body": {"files": [
                {
                    "bytes": base64::engine::general_purpose::STANDARD.encode("apple-bytes"),
                    "filename": "apple.txt",
                    "mimeType": "text/plain"
                },
                {
                    "bytes": base64::engine::general_purpose::STANDARD.encode("pear-bytes"),
                    "filename": "pear.txt",
                    "mimeType": "text/plain"
                }
            ]}}),
        )
        .await
        .unwrap();
    assert!(!call_result.is_error);
    let crate::transport::ContentItem::Text { text, .. } = &call_result.content[0] else {
        panic!("expected text content");
    };
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(text).unwrap()["received"],
        serde_json::json!("files")
    );

    let invalid_files = store
        .call_tool(
            store_instance_id("forms"),
            "submitFiles",
            serde_json::json!({"body": {"files": ["not-a-file"]}}),
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(invalid_files.contains("body.files[0]"));
}

#[tokio::test]
async fn openapi_tools_serialize_parameters_by_openapi_style() {
    let base_url = spawn_openapi_http_fixture().await;
    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: None,
        store: Some(JsonStoreConfig::memory()),
        namespace: Some(format!("openapi-parameter-style-{}", uuid::Uuid::new_v4())),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();
    let spec = serde_json::json!({
        "openapi": "3.0.0",
        "info": { "title": "Search", "version": "2026.1" },
        "servers": [{ "url": base_url }],
        "paths": {
            "/search/{ids}": {
                "post": {
                    "operationId": "searchItems",
                    "parameters": [
                        { "name": "ids", "in": "path", "required": true, "schema": { "type": "array", "items": { "type": "string" } } },
                        { "name": "tag", "in": "query", "style": "form", "explode": true, "schema": { "type": "array", "items": { "type": "string" } } },
                        { "name": "compact", "in": "query", "style": "form", "explode": false, "schema": { "type": "array", "items": { "type": "string" } } },
                        { "name": "x-flags", "in": "header", "schema": { "type": "array", "items": { "type": "string" } } }
                    ]
                }
            }
        }
    });

    store
        .import_openapi_service_from_spec("search", "memory://search", spec)
        .await
        .unwrap();
    store
        .connect_service(store_instance_id("search"))
        .await
        .unwrap();

    let call_result = store
        .call_tool(
            store_instance_id("search"),
            "searchItems",
            serde_json::json!({
                "ids": ["a", "b"],
                "tag": ["red", "blue"],
                "compact": ["one", "two"],
                "x-flags": ["fast", "safe"]
            }),
        )
        .await
        .unwrap();
    assert!(!call_result.is_error);
    let crate::transport::ContentItem::Text { text, .. } = &call_result.content[0] else {
        panic!("expected text content");
    };
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(text).unwrap()["received"],
        serde_json::json!("parameters")
    );
}

#[tokio::test]
async fn openapi_query_parameters_honor_allow_reserved() {
    let base_url = spawn_openapi_http_fixture().await;
    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: None,
        store: Some(JsonStoreConfig::memory()),
        namespace: Some(format!("openapi-allow-reserved-{}", uuid::Uuid::new_v4())),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();
    let spec = serde_json::json!({
        "openapi": "3.0.0",
        "info": { "title": "Reserved", "version": "2026.1" },
        "servers": [{ "url": base_url }],
        "paths": {
            "/reserved": {
                "post": {
                    "operationId": "sendReservedQuery",
                    "parameters": [
                        { "name": "raw", "in": "query", "allowReserved": true, "schema": { "type": "string" } },
                        { "name": "encoded", "in": "query", "schema": { "type": "string" } }
                    ]
                }
            }
        }
    });

    store
        .import_openapi_service_from_spec("reserved", "memory://reserved", spec)
        .await
        .unwrap();
    store
        .connect_service(store_instance_id("reserved"))
        .await
        .unwrap();

    let call_result = store
        .call_tool(
            store_instance_id("reserved"),
            "sendReservedQuery",
            serde_json::json!({
                "raw": "https://example.com/a,b;c=1",
                "encoded": "https://example.com/a,b;c=1"
            }),
        )
        .await
        .unwrap();
    assert!(!call_result.is_error);
    let crate::transport::ContentItem::Text { text, .. } = &call_result.content[0] else {
        panic!("expected text content");
    };
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(text).unwrap()["received"],
        serde_json::json!("reserved")
    );
}

#[tokio::test]
async fn openapi_query_parameters_support_deep_object_style() {
    let base_url = spawn_openapi_http_fixture().await;
    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: None,
        store: Some(JsonStoreConfig::memory()),
        namespace: Some(format!("openapi-deep-object-{}", uuid::Uuid::new_v4())),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();
    let spec = serde_json::json!({
        "openapi": "3.0.0",
        "info": { "title": "Deep Object", "version": "2026.1" },
        "servers": [{ "url": base_url }],
        "paths": {
            "/deep": {
                "post": {
                    "operationId": "sendDeepObjectQuery",
                    "parameters": [
                        { "name": "filter", "in": "query", "style": "deepObject", "explode": true, "schema": { "type": "object", "properties": { "color": { "type": "string" }, "size": { "type": "string" } } } }
                    ]
                }
            }
        }
    });

    store
        .import_openapi_service_from_spec("deep", "memory://deep", spec)
        .await
        .unwrap();
    store
        .connect_service(store_instance_id("deep"))
        .await
        .unwrap();

    let call_result = store
        .call_tool(
            store_instance_id("deep"),
            "sendDeepObjectQuery",
            serde_json::json!({
                "filter": {
                    "color": "red",
                    "size": "large"
                }
            }),
        )
        .await
        .unwrap();
    assert!(!call_result.is_error);
    let crate::transport::ContentItem::Text { text, .. } = &call_result.content[0] else {
        panic!("expected text content");
    };
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(text).unwrap()["received"],
        serde_json::json!("deep-object")
    );
}

#[tokio::test]
async fn openapi_path_parameters_support_label_and_matrix_styles() {
    let base_url = spawn_openapi_http_fixture().await;
    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: None,
        store: Some(JsonStoreConfig::memory()),
        namespace: Some(format!("openapi-path-style-{}", uuid::Uuid::new_v4())),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();
    let spec = serde_json::json!({
        "openapi": "3.0.0",
        "info": { "title": "Path Styles", "version": "2026.1" },
        "servers": [{ "url": base_url }],
        "paths": {
            "/styled/{label}/{id}": {
                "post": {
                    "operationId": "sendStyledPath",
                    "parameters": [
                        { "name": "label", "in": "path", "required": true, "style": "label", "schema": { "type": "array", "items": { "type": "string" } } },
                        { "name": "id", "in": "path", "required": true, "style": "matrix", "explode": true, "schema": { "type": "array", "items": { "type": "string" } } }
                    ]
                }
            }
        }
    });

    store
        .import_openapi_service_from_spec("pathstyles", "memory://pathstyles", spec)
        .await
        .unwrap();
    store
        .connect_service(store_instance_id("pathstyles"))
        .await
        .unwrap();

    let call_result = store
        .call_tool(
            store_instance_id("pathstyles"),
            "sendStyledPath",
            serde_json::json!({
                "label": ["red", "blue"],
                "id": ["sku-1", "sku-2"]
            }),
        )
        .await
        .unwrap();
    assert!(!call_result.is_error);
    let crate::transport::ContentItem::Text { text, .. } = &call_result.content[0] else {
        panic!("expected text content");
    };
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(text).unwrap()["received"],
        serde_json::json!("styled-path")
    );
}

#[tokio::test]
async fn openapi_tools_reject_missing_required_arguments_before_request() {
    let base_url = spawn_openapi_http_fixture().await;
    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: None,
        store: Some(JsonStoreConfig::memory()),
        namespace: Some(format!("openapi-required-{}", uuid::Uuid::new_v4())),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();
    let spec = serde_json::json!({
        "openapi": "3.0.0",
        "info": { "title": "Required", "version": "2026.1" },
        "servers": [{ "url": base_url }],
        "paths": {
            "/items/{sku}": {
                "post": {
                    "operationId": "updateItem",
                    "parameters": [{ "name": "sku", "in": "path", "required": true, "schema": { "type": "string" } }],
                    "requestBody": { "required": true, "content": { "application/json": { "schema": { "type": "object" } } } }
                }
            }
        }
    });

    store
        .import_openapi_service_from_spec("required", "memory://required", spec)
        .await
        .unwrap();
    store
        .connect_service(store_instance_id("required"))
        .await
        .unwrap();

    let missing_path = store
        .call_tool(
            store_instance_id("required"),
            "updateItem",
            serde_json::json!({"body": {"name": "apple"}}),
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(missing_path.contains("path.sku"));

    let missing_body = store
        .call_tool(
            store_instance_id("required"),
            "updateItem",
            serde_json::json!({"sku": "sku-1"}),
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(missing_body.contains("body"));
}

#[tokio::test]
async fn openapi_tools_honor_read_only_and_write_only_request_fields() {
    let base_url = spawn_openapi_http_fixture().await;
    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: None,
        store: Some(JsonStoreConfig::memory()),
        namespace: Some(format!("openapi-read-write-only-{}", uuid::Uuid::new_v4())),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();
    let spec = serde_json::json!({
        "openapi": "3.0.0",
        "info": { "title": "Read Write Only", "version": "2026.1" },
        "servers": [{ "url": base_url }],
        "paths": {
            "/items": {
                "post": {
                    "operationId": "createReadWriteItem",
                    "requestBody": {
                        "required": true,
                        "content": {
                            "application/json": {
                                "schema": {
                                    "type": "object",
                                    "required": ["id", "name", "secret"],
                                    "properties": {
                                        "id": { "type": "string", "readOnly": true },
                                        "name": { "type": "string" },
                                        "secret": { "type": "string", "writeOnly": true }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    });

    store
        .import_openapi_service_from_spec("readonly", "memory://readonly", spec)
        .await
        .unwrap();
    store
        .connect_service(store_instance_id("readonly"))
        .await
        .unwrap();

    let tools = store
        .list_tools(store_instance_id("readonly"))
        .await
        .unwrap();
    let tool = tools
        .iter()
        .find(|tool| tool.name == "createReadWriteItem")
        .unwrap();
    assert!(tool.input_schema["properties"]["body"]["properties"]
        .get("id")
        .is_none());
    assert_eq!(
        tool.input_schema["properties"]["body"]["properties"]["secret"]["writeOnly"],
        serde_json::json!(true)
    );
    assert_eq!(
        tool.input_schema["properties"]["body"]["required"],
        serde_json::json!(["name", "secret"])
    );

    let read_only_error = store
        .call_tool(
            store_instance_id("readonly"),
            "createReadWriteItem",
            serde_json::json!({
                "body": { "id": "server-generated", "name": "apple", "secret": "token" }
            }),
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(read_only_error.contains("body.id is readOnly and cannot be sent in a request"));

    let call_result = store
        .call_tool(
            store_instance_id("readonly"),
            "createReadWriteItem",
            serde_json::json!({
                "body": { "name": "apple", "secret": "token" }
            }),
        )
        .await
        .unwrap();
    assert!(!call_result.is_error);
}

#[tokio::test]
async fn openapi_tools_validate_input_schema_before_request() {
    let base_url = spawn_openapi_http_fixture().await;
    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: None,
        store: Some(JsonStoreConfig::memory()),
        namespace: Some(format!(
            "openapi-schema-validation-{}",
            uuid::Uuid::new_v4()
        )),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();
    let spec = serde_json::json!({
        "openapi": "3.0.0",
        "info": { "title": "Validation", "version": "2026.1" },
        "servers": [{ "url": base_url }],
        "paths": {
            "/items": {
                "post": {
                    "operationId": "createValidatedItem",
                    "parameters": [
                        { "name": "limit", "in": "query", "schema": { "type": "integer", "minimum": 1, "maximum": 20 } },
                        { "name": "status", "in": "query", "schema": { "type": "string", "enum": ["draft", "published"] } },
                        { "name": "request_id", "in": "query", "schema": { "type": "string", "format": "uuid" } },
                        { "name": "filter_pattern", "in": "query", "schema": { "type": "string", "format": "regex" } }
                    ],
                    "requestBody": {
                        "required": true,
                        "content": {
                            "application/json": {
                                "schema": {
                                    "type": "object",
                                    "required": ["name"],
                                    "properties": {
                                        "name": { "type": "string", "minLength": 3, "pattern": "^item-[0-9]+$" },
                                        "code": { "type": "string", "maxLength": 4 },
                                        "price": { "type": "number", "minimum": 0, "exclusiveMinimum": true },
                                        "discount": { "type": "number", "exclusiveMaximum": 1 },
                                        "quantity": { "type": "integer", "multipleOf": 5 },
                                        "publish_date": { "type": "string", "format": "date" },
                                        "updated_at": { "type": "string", "format": "date-time" },
                                        "callback": { "type": "string", "format": "url" },
                                        "resource_uri": { "type": "string", "format": "uri" },
                                        "resource_ref": { "type": "string", "format": "uri-reference" },
                                        "unicode_iri": { "type": "string", "format": "iri" },
                                        "unicode_ref": { "type": "string", "format": "iri-reference" },
                                        "contact": { "type": "string", "format": "email" },
                                        "host": { "type": "string", "format": "hostname" },
                                        "ipv4": { "type": "string", "format": "ipv4" },
                                        "ipv6": { "type": "string", "format": "ipv6" },
                                        "pointer": { "type": "string", "format": "json-pointer" },
                                        "relative_pointer": { "type": "string", "format": "relative-json-pointer" },
                                        "composed": { "allOf": [{ "type": "string", "minLength": 3 }, { "type": "string", "pattern": "^ok-" }] },
                                        "choice": { "anyOf": [{ "type": "string", "enum": ["alpha"] }, { "type": "integer", "minimum": 10 }] },
                                        "exclusive": { "oneOf": [{ "type": "string", "minLength": 2 }, { "type": "string", "pattern": "^a" }] },
                                        "blocked": { "type": "string", "not": { "enum": ["forbidden"] } },
                                        "tags": { "type": "array", "minItems": 1, "maxItems": 2, "uniqueItems": true, "items": { "type": "string", "minLength": 2 } },
                                        "metadata": {
                                            "type": "object",
                                            "properties": { "owner": { "type": "string" } },
                                            "additionalProperties": false
                                        },
                                        "labels": {
                                            "type": "object",
                                            "additionalProperties": { "type": "string", "minLength": 2 }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    });

    store
        .import_openapi_service_from_spec("validation", "memory://validation", spec)
        .await
        .unwrap();
    store
        .connect_service(store_instance_id("validation"))
        .await
        .unwrap();

    let invalid = store
        .call_tool(
            store_instance_id("validation"),
            "createValidatedItem",
            serde_json::json!({
                "limit": "ten",
                "status": "archived",
                "body": { "tags": ["ok", 1] }
            }),
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(invalid.contains("query.limit must be an integer"));
    assert!(invalid.contains("query.status must match one of the declared enum values"));
    assert!(invalid.contains("body.name is required"));
    assert!(invalid.contains("body.tags[1] must be a string"));

    let invalid_constraints = store
        .call_tool(
            store_instance_id("validation"),
            "createValidatedItem",
            serde_json::json!({
                "limit": 0,
                "status": "draft",
                "request_id": "not-a-uuid",
                "filter_pattern": "[",
                "body": { "name": "x", "code": "abcde", "price": 0, "discount": 1, "quantity": 7, "publish_date": "2026-02-30", "updated_at": "2026-01-01 10:00:00", "callback": "ftp://example.test/hook", "resource_uri": "not a uri", "resource_ref": "bad ref space", "unicode_iri": "relative/路径", "unicode_ref": "bad ref space", "contact": "not-email", "host": "-bad.example", "ipv4": "999.0.0.1", "ipv6": "not-ipv6", "pointer": "/items/~2bad", "relative_pointer": "01/name", "composed": "no", "choice": true, "exclusive": "abc", "blocked": "forbidden", "tags": [], "metadata": { "extra": true }, "labels": { "color": "r" } }
            }),
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(invalid_constraints.contains("query.limit must be greater than or equal to 1"));
    assert!(invalid_constraints.contains("query.request_id must be a valid UUID"));
    assert!(invalid_constraints.contains("query.filter_pattern must be a valid regular expression"));
    assert!(invalid_constraints.contains("body.name length must be at least 3"));
    assert!(invalid_constraints.contains("body.name must match pattern ^item-[0-9]+$"));
    assert!(invalid_constraints.contains("body.code length must be at most 4"));
    assert!(invalid_constraints.contains("body.price must be greater than 0"));
    assert!(invalid_constraints.contains("body.discount must be less than 1"));
    assert!(invalid_constraints.contains("body.quantity must be a multiple of 5"));
    assert!(invalid_constraints.contains("body.publish_date must match date format YYYY-MM-DD"));
    assert!(invalid_constraints.contains("body.updated_at must match RFC3339 date-time format"));
    assert!(invalid_constraints.contains("body.callback must be a valid HTTP(S) URL"));
    assert!(invalid_constraints.contains("body.resource_uri must be a valid absolute URI"));
    assert!(invalid_constraints.contains("body.resource_ref must be a valid URI reference"));
    assert!(invalid_constraints.contains("body.unicode_iri must be a valid IRI"));
    assert!(invalid_constraints.contains("body.unicode_ref must be a valid IRI reference"));
    assert!(invalid_constraints.contains("body.contact must be a valid email address"));
    assert!(invalid_constraints.contains("body.host must be a valid hostname"));
    assert!(invalid_constraints.contains("body.ipv4 must be a valid IPv4 address"));
    assert!(invalid_constraints.contains("body.ipv6 must be a valid IPv6 address"));
    assert!(invalid_constraints.contains("body.pointer must be a valid JSON Pointer"));
    assert!(
        invalid_constraints.contains("body.relative_pointer must be a valid relative JSON Pointer")
    );
    assert!(invalid_constraints.contains("body.composed length must be at least 3"));
    assert!(invalid_constraints.contains("body.composed must match pattern ^ok-"));
    assert!(invalid_constraints.contains("body.choice must match at least one anyOf schema"));
    assert!(invalid_constraints.contains("body.exclusive must match exactly one oneOf schema"));
    assert!(invalid_constraints.contains("body.blocked must not match not schema"));
    assert!(invalid_constraints.contains("body.tags must contain at least 1 item(s)"));
    assert!(invalid_constraints.contains("body.metadata.extra is not allowed"));
    assert!(invalid_constraints.contains("body.labels.color length must be at least 2"));

    let too_many_items = store
        .call_tool(
            store_instance_id("validation"),
            "createValidatedItem",
            serde_json::json!({
                "limit": 21,
                "status": "draft",
                "request_id": "550e8400-e29b-41d4-a716-446655440000",
                "filter_pattern": "^item-[0-9]+$",
                "body": { "name": "item-123", "code": "abcd", "price": 1, "discount": 0.5, "quantity": 10, "publish_date": "2026-01-01", "updated_at": "2026-01-01T10:00:00Z", "callback": "https://example.test/hook", "resource_uri": "mcpstore://items/123", "resource_ref": "../items/123?view=full#meta", "unicode_iri": "https://例子.测试/路径", "unicode_ref": "../路径?键=值", "contact": "ops@example.test", "host": "api.example.test", "ipv4": "192.0.2.1", "ipv6": "2001:db8::1", "pointer": "/items/0/name", "relative_pointer": "0#", "composed": "ok-ready", "choice": "alpha", "exclusive": "zz", "blocked": "allowed", "tags": ["a", "bb", "cc"] }
            }),
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(too_many_items.contains("query.limit must be less than or equal to 20"));
    assert!(too_many_items.contains("body.tags must contain at most 2 item(s)"));
    assert!(too_many_items.contains("body.tags[0] length must be at least 2"));

    let duplicate_items = store
        .call_tool(
            store_instance_id("validation"),
            "createValidatedItem",
            serde_json::json!({
                "limit": 10,
                "status": "draft",
                "request_id": "550e8400-e29b-41d4-a716-446655440000",
                "filter_pattern": "^item-[0-9]+$",
                "body": { "name": "item-123", "code": "abcd", "price": 1, "discount": 0.5, "quantity": 10, "publish_date": "2026-01-01", "updated_at": "2026-01-01T10:00:00Z", "callback": "https://example.test/hook", "resource_uri": "mcpstore://items/123", "resource_ref": "../items/123?view=full#meta", "unicode_iri": "https://例子.测试/路径", "unicode_ref": "../路径?键=值", "contact": "ops@example.test", "host": "api.example.test", "ipv4": "192.0.2.1", "ipv6": "2001:db8::1", "pointer": "/items/0/name", "relative_pointer": "1/items/0", "composed": "ok-ready", "choice": "alpha", "exclusive": "zz", "blocked": "allowed", "tags": ["bb", "bb"] }
            }),
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(duplicate_items.contains("body.tags must contain unique items"));

    let call_result = store
        .call_tool(
            store_instance_id("validation"),
            "createValidatedItem",
            serde_json::json!({
                "limit": 10,
                "status": "draft",
                "request_id": "550e8400-e29b-41d4-a716-446655440000",
                "filter_pattern": "^item-[0-9]+$",
                "body": { "name": "item-123", "code": "abcd", "price": 1.5, "discount": 0.5, "quantity": 10, "publish_date": "2026-01-01", "updated_at": "2026-01-01T10:00:00Z", "callback": "https://example.test/hook", "resource_uri": "mcpstore://items/123", "resource_ref": "../items/123?view=full#meta", "unicode_iri": "https://例子.测试/路径", "unicode_ref": "../路径?键=值", "contact": "ops@example.test", "host": "api.example.test", "ipv4": "192.0.2.1", "ipv6": "2001:db8::1", "pointer": "/items/0/~1escaped~0name", "relative_pointer": "0/items/0", "composed": "ok-ready", "choice": 10, "exclusive": "zz", "blocked": "allowed", "tags": ["fruit"], "metadata": { "owner": "ops" }, "labels": { "color": "red" } }
            }),
        )
        .await
        .unwrap();
    assert!(!call_result.is_error);
}

#[tokio::test]
async fn openapi_import_options_apply_security_to_tools_and_resources() {
    let base_url = spawn_openapi_auth_http_fixture().await;
    let spec = serde_json::json!({
        "openapi": "3.0.0",
        "info": { "title": "Secure Inventory", "version": "2026.1" },
        "servers": [{ "url": base_url }],
        "components": {
            "securitySchemes": {
                "ApiKeyAuth": { "type": "apiKey", "in": "header", "name": "x-api-key" }
            }
        },
        "security": [{ "ApiKeyAuth": [] }],
        "paths": {
            "/secure/items": {
                "get": { "operationId": "listSecureItems", "summary": "List secure items" },
                "post": { "operationId": "createSecureItem", "requestBody": { "required": true } }
            }
        }
    });

    let missing_auth_store = MCPStore::setup_with_options(StoreOptions {
        config_path: None,
        store: Some(JsonStoreConfig::memory()),
        namespace: Some(format!("openapi-auth-missing-{}", uuid::Uuid::new_v4())),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();
    missing_auth_store
        .import_openapi_service_from_spec("secure", "memory://secure", spec.clone())
        .await
        .unwrap();
    missing_auth_store
        .connect_service(store_instance_id("secure"))
        .await
        .unwrap();
    assert!(missing_auth_store
        .call_tool(
            store_instance_id("secure"),
            "createSecureItem",
            serde_json::json!({"body": {"sku": "sku-1"}}),
        )
        .await
        .unwrap_err()
        .to_string()
        .contains("missing auth value"));

    let header_store = MCPStore::setup_with_options(StoreOptions {
        config_path: None,
        store: Some(JsonStoreConfig::memory()),
        namespace: Some(format!("openapi-auth-header-{}", uuid::Uuid::new_v4())),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();
    header_store
        .import_openapi_service_from_spec_with_options(
            "secure",
            "memory://secure",
            spec.clone(),
            crate::openapi::OpenApiImportOptions {
                headers: HashMap::from([("x-api-key".to_string(), "secret".to_string())]),
                auth: serde_json::Map::new(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    header_store
        .connect_service(store_instance_id("secure"))
        .await
        .unwrap();
    assert!(header_store
        .call_tool(
            store_instance_id("secure"),
            "createSecureItem",
            serde_json::json!({"body": {"sku": "sku-1"}}),
        )
        .await
        .is_ok());

    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: None,
        store: Some(JsonStoreConfig::memory()),
        namespace: Some(format!("openapi-auth-{}", uuid::Uuid::new_v4())),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();
    let result = store
        .import_openapi_service_from_spec_with_options(
            "secure",
            "memory://secure",
            spec,
            crate::openapi::OpenApiImportOptions {
                headers: HashMap::new(),
                auth: serde_json::json!({ "ApiKeyAuth": "secret" })
                    .as_object()
                    .unwrap()
                    .clone(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    store
        .connect_service(store_instance_id("secure"))
        .await
        .unwrap();
    assert!(result.security_schemes.contains_key("ApiKeyAuth"));
    assert_eq!(result.security.len(), 1);

    let call_result = store
        .call_tool(
            store_instance_id("secure"),
            "createSecureItem",
            serde_json::json!({"body": {"sku": "sku-1"}}),
        )
        .await
        .unwrap();
    assert!(!call_result.is_error);

    let resource = store
        .read_resource(
            store_instance_id("secure"),
            "openapi://secure/listSecureItems",
        )
        .await
        .unwrap();
    assert!(resource["contents"][0]["text"]
        .as_str()
        .unwrap()
        .contains("secured"));
}

#[tokio::test]
async fn swap_store_failure_keeps_active_source_usable() {
    let path = temp_config_path();
    let store = MCPStore::setup(Some(&path)).unwrap();
    store
        .add_service("svc", agent_only_config("agent-a"))
        .await
        .unwrap();

    let error = store
        .swap_store(&JsonStoreConfig::new(
            "does-not-exist",
            serde_json::Value::Null,
        ))
        .await
        .unwrap_err();

    assert!(error.to_string().contains("does-not-exist"));
    assert_eq!(store.current_store_name().await, "memory");
    assert!(store
        .kv()
        .get_entity("service_definitions", "svc")
        .await
        .unwrap()
        .is_some());

    std::fs::remove_file(path).ok();
}

#[tokio::test]
async fn swap_store_migrates_runtime_cache() {
    let path = temp_config_path();
    let store = MCPStore::setup(Some(&path)).unwrap();
    store
        .add_service("svc", agent_only_config("agent-a"))
        .await
        .unwrap();
    let instance_id = instance_id("svc", agent_scope("agent-a"));

    let result = store.swap_store(&JsonStoreConfig::memory()).await.unwrap();
    assert!(result.copied > 0);

    assert!(store
        .kv()
        .get_entity("service_instances", &instance_id.to_string())
        .await
        .unwrap()
        .is_some());
    let agent_instances = store
        .list_scope_instances(&agent_scope("agent-a"))
        .await
        .unwrap();
    assert_eq!(agent_instances.len(), 1);
    assert_eq!(agent_instances[0].instance_id, instance_id);

    std::fs::remove_file(path).ok();
}

#[tokio::test]
async fn swap_store_updates_namespace() {
    let path = temp_config_path();
    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: Some(path.clone()),
        store: Some(JsonStoreConfig::memory()),
        namespace: Some("before-switch".to_string()),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();
    store.add_service("svc", stdio_config()).await.unwrap();

    let result = store.swap_store(&JsonStoreConfig::memory()).await.unwrap();

    assert_eq!(store.namespace(), "before-switch");

    let inspect = store.kv_inspect().await.unwrap();
    assert_eq!(inspect["namespace"], serde_json::json!("before-switch"));
    let collections = inspect["collections"].as_array().unwrap();
    assert!(collections.iter().any(|value| {
        value
            .as_str()
            .map(|text| text.starts_with("before-switch:entity:service_definitions"))
            .unwrap_or(false)
    }));

    std::fs::remove_file(path).ok();
}

#[tokio::test]
async fn swap_store_preserves_concurrent_writes() {
    let path = temp_config_path();
    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: Some(path.clone()),
        store: Some(JsonStoreConfig::memory()),
        namespace: Some("concurrent-before".to_string()),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();
    for index in 0..500 {
        store
            .kv()
            .put_entity(
                "clients",
                &format!("seed-{index}"),
                serde_json::json!({"index": index}),
            )
            .await
            .unwrap();
    }

    let writer_store = store.clone();
    let writer = async move {
        for index in 0..100 {
            writer_store
                .kv()
                .put_entity(
                    "clients",
                    &format!("live-{index}"),
                    serde_json::json!({"index": index}),
                )
                .await
                .unwrap();
            tokio::task::yield_now().await;
        }
    };
    let target_config = JsonStoreConfig::memory();
    let migration = store.swap_store(&target_config);
    let ((), result) = tokio::join!(writer, migration);
    result.unwrap();

    for index in 0..100 {
        assert!(
            store
                .kv()
                .get_entity("clients", &format!("live-{index}"))
                .await
                .unwrap()
                .is_some(),
            "missing live-{index}"
        );
    }

    std::fs::remove_file(path).ok();
}

#[tokio::test]
async fn cache_inspect_includes_session_collections() {
    let path = temp_config_path();
    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: Some(path.clone()),
        store: Some(JsonStoreConfig::memory()),
        namespace: Some("inspect-sessions".to_string()),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();
    let session_key = "store:s1";

    store
        .kv()
        .put_entity(
            "sessions",
            session_key,
            serde_json::json!({
                "session_key": session_key,
                "session_id": "s1",
                "scope": "store",
                "agent_id": null,
                "created_at": 100,
                "updated_at": 100,
                "last_active": 100,
                "lease_seconds": null,
                "expires_at": null,
                "version": 1,
                "metadata": {}
            }),
        )
        .await
        .unwrap();
    store
        .kv()
        .put_relation(
            "session_services",
            session_key,
            serde_json::json!({
                "session_key": session_key,
                "services": [],
                "updated_at": 100,
                "version": 1
            }),
        )
        .await
        .unwrap();
    store
        .kv()
        .put_relation(
            "session_tools",
            session_key,
            serde_json::json!({
                "session_key": session_key,
                "mode": "allowlist",
                "tools": [],
                "updated_at": 100,
                "version": 1
            }),
        )
        .await
        .unwrap();
    store
        .kv()
        .put_state(
            "session_status",
            session_key,
            serde_json::json!({
                "session_key": session_key,
                "status": "active",
                "updated_at": 100,
                "version": 1,
                "reason": null
            }),
        )
        .await
        .unwrap();
    store
        .kv()
        .put_event(
            "session_events",
            "store:s1:0001",
            serde_json::json!({
                "session_key": session_key,
                "event_type": "create",
                "occurred_at": 100,
                "payload": {}
            }),
        )
        .await
        .unwrap();

    let inspect = store.kv_inspect().await.unwrap();
    assert_eq!(inspect["counts"]["entities"]["sessions"], 1);
    assert_eq!(inspect["counts"]["relations"]["session_services"], 1);
    assert_eq!(inspect["counts"]["relations"]["session_tools"], 1);
    assert_eq!(inspect["counts"]["states"]["session_status"], 1);
    assert_eq!(inspect["counts"]["events"]["session_events"], 1);
    let collections = inspect["collections"].as_array().unwrap();
    for suffix in [
        "entity:sessions",
        "relations:session_services",
        "relations:session_tools",
        "state:session_status",
        "event:session_events",
    ] {
        let expected = format!("inspect-sessions:{suffix}");
        assert!(collections
            .iter()
            .any(|value| value.as_str() == Some(expected.as_str())));
    }
    assert_eq!(inspect["request_metrics"]["available"], true);
    assert!(
        inspect["request_metrics"]["total_requests"]
            .as_u64()
            .unwrap()
            > 0
    );

    store.reset_kv_request_metrics().await.unwrap();
    let after_reset = store.kv_inspect().await.unwrap();
    assert_eq!(after_reset["request_metrics"]["total_requests"], 0);
    assert_eq!(after_reset["request_metrics"]["hits"], 0);
    assert_eq!(after_reset["request_metrics"]["misses"], 0);

    std::fs::remove_file(path).ok();
}

#[tokio::test]
async fn memory_cache_storage_writes_cache_layers_through_openkeyv() {
    let path = temp_config_path();
    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: Some(path.clone()),
        store: Some(JsonStoreConfig::memory()),
        namespace: Some("test-openkeyv-memory".to_string()),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();

    store.add_service("svc", stdio_config()).await.unwrap();

    assert_eq!(store.current_store_name().await, "memory");
    assert!(store
        .kv()
        .get_entity("service_definitions", "svc")
        .await
        .unwrap()
        .is_some());
    assert!(store
        .kv()
        .get_state(
            "service_state",
            &format!("{}@control", store_instance_id("svc")),
        )
        .await
        .unwrap()
        .is_some());

    std::fs::remove_file(path).ok();
}

#[tokio::test]
async fn swap_store_to_openkeyv_memory_migrates_runtime_cache() {
    let path = temp_config_path();
    let store = MCPStore::setup(Some(&path)).unwrap();
    store.add_service("svc", stdio_config()).await.unwrap();

    let result = store.swap_store(&JsonStoreConfig::memory()).await.unwrap();

    assert_eq!(store.current_store_name().await, "memory");
    assert!(store
        .kv()
        .get_entity("service_definitions", "svc")
        .await
        .unwrap()
        .is_some());

    std::fs::remove_file(path).ok();
}

#[tokio::test]
async fn update_and_patch_service_update_runtime_cache() {
    let path = temp_config_path();
    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: Some(path.clone()),
        store: Some(JsonStoreConfig::memory()),
        namespace: Some("test-update-patch".to_string()),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();
    store.add_service("svc", stdio_config()).await.unwrap();

    let mut updated = stdio_config();
    updated.args = vec!["updated".to_string()];
    store.update_service("svc", updated).await.unwrap();
    let config = store
        .get_effective_config("svc", &store_scope())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(config["args"], serde_json::json!(["updated"]));

    store
        .patch_service("svc", serde_json::json!({"description": "patched"}))
        .await
        .unwrap();
    let config = store
        .get_effective_config("svc", &store_scope())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(config["description"], serde_json::json!("patched"));
}

#[tokio::test]
async fn event_history_and_cache_health_are_reported() {
    let path = temp_config_path();
    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: Some(path.clone()),
        store: Some(JsonStoreConfig::memory()),
        namespace: Some("test-event-health".to_string()),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();

    store
        .publish_event("TEST_EVENT", serde_json::json!({"ok": true}), true)
        .await
        .unwrap();
    let history = store.event_history(10).await;
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].event_type, "TEST_EVENT");

    store.add_service("svc", stdio_config()).await.unwrap();
    let health = store.kv_health_check().await.unwrap();
    assert_eq!(health["store"], serde_json::json!("memory"));
    assert!(health["entities"]
        .as_array()
        .unwrap()
        .contains(&serde_json::json!("service_definitions")));
    // Memory carries no stats capability: no engine block, not a zero-filled one.
    assert!(health.get("engine").is_none());

    std::fs::remove_file(path).ok();
}

#[tokio::test]
async fn disabling_event_history_does_not_disable_event_delivery() {
    let path = temp_config_path();
    let mut diagnostics = CoreDiagnosticsOptions::default();
    diagnostics.event_history.enabled = false;
    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: Some(path.clone()),
        store: Some(JsonStoreConfig::memory()),
        namespace: Some("test-event-history-disabled".to_string()),
        diagnostics: Some(diagnostics),
        panel: PanelRole::ControlPanel,
    })
    .unwrap();
    let mut events = store.event_bus().subscribe_all();

    store
        .publish_event("TEST_EVENT", serde_json::json!({"ok": true}), true)
        .await
        .unwrap();

    let delivered = events.recv().await.unwrap();
    assert_eq!(delivered.event_type, "TEST_EVENT");
    assert!(store.event_history(10).await.is_empty());
    let capabilities = store.event_capability_report_entry().await;
    assert!(!capabilities.history);
    assert_eq!(capabilities.history_capacity, 0);

    std::fs::remove_file(path).ok();
}

#[tokio::test]
async fn list_tools_uses_registry_without_transport_connection() {
    let path = temp_config_path();
    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: Some(path.clone()),
        store: Some(JsonStoreConfig::memory()),
        namespace: Some("test-list-tools-registry".to_string()),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();
    store.add_service("svc", stdio_config()).await.unwrap();

    let tools = store.list_tools(store_instance_id("svc")).await.unwrap();
    assert!(tools.is_empty());

    std::fs::remove_file(path).ok();
}

fn registry_tool(name: &str) -> crate::registry::ToolInfo {
    crate::registry::ToolInfo {
        name: name.to_string(),
        title: None,
        description: format!("{name} description"),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {
                "message": {"type": "string"},
                "debug": {"type": "boolean"}
            },
            "required": ["message"]
        }),
        output_schema: None,
        annotations: None,
        icons: None,
        meta: None,
    }
}

async fn install_registry_tools(
    store: &MCPStore,
    instance_id: InstanceId,
    tools: Vec<crate::registry::ToolInfo>,
) {
    store
        .upsert_instance_tools_projection(instance_id, &tools)
        .await
        .unwrap();
}

#[tokio::test]
async fn tool_route_rules_affect_only_the_addressed_instance_view() {
    let path = temp_config_path();
    let store = MCPStore::setup(Some(&path)).unwrap();
    store.add_service("svc", stdio_config()).await.unwrap();
    let instance_id = store_instance_id("svc");
    install_registry_tools(&store, instance_id, vec![registry_tool("echo")]).await;

    let rule = store
        .set_tool_route(
            instance_id,
            "echo",
            crate::ToolRoutePatch::default()
                .with_display_name("say")
                .with_description("Send a message")
                .rename_argument("message", "text")
                .hide_argument("debug", false)
                .with_tag("friendly"),
        )
        .await
        .unwrap();
    assert_eq!(rule.instance_id, instance_id);
    assert_eq!(rule.service_name, "svc");
    assert_eq!(rule.scope, store_scope());
    assert_eq!(rule.tool_name, "echo");
    assert_eq!(rule.common.display_name.as_deref(), Some("say"));

    let entries = store
        .list_tool_entries_for_instance(instance_id)
        .await
        .unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name, "say");
    assert_eq!(entries[0].tool_name, "echo");
    assert_eq!(entries[0].description, "Send a message");
    assert!(entries[0].input_schema["properties"].get("text").is_some());
    assert!(entries[0].input_schema["properties"]
        .get("message")
        .is_none());
    assert!(entries[0].input_schema["properties"].get("debug").is_none());

    assert_eq!(
        store
            .get_tool_route(instance_id, "say")
            .await
            .unwrap()
            .unwrap()
            .tool_name,
        "echo"
    );
    assert_eq!(store.list_tool_routes().await.unwrap().len(), 1);
    store.remove_tool_route(instance_id, "say").await.unwrap();
    assert!(store
        .get_tool_route(instance_id, "echo")
        .await
        .unwrap()
        .is_none());

    std::fs::remove_file(path).ok();
}

#[tokio::test]
async fn rust_tool_route_builders_create_instance_owned_rules() {
    let path = temp_config_path();
    let store = MCPStore::setup(Some(&path)).unwrap();
    store.add_service("svc", stdio_config()).await.unwrap();
    let instance_id = store_instance_id("svc");
    install_registry_tools(
        &store,
        instance_id,
        vec![
            registry_tool("friendly"),
            registry_tool("renamed"),
            registry_tool("validated"),
        ],
    )
    .await;

    let friendly = store
        .create_llm_friendly_tool_route(
            instance_id,
            "friendly",
            Some("friendly_simple"),
            Some("Friendly tool"),
            true,
            true,
        )
        .await
        .unwrap();
    assert_eq!(friendly.instance_id, instance_id);
    assert!(friendly.common.tags.contains(&"llm-friendly".to_string()));
    assert!(friendly
        .arguments
        .iter()
        .any(|argument| { argument.original_name == "debug" && argument.hidden }));
    assert!(friendly.safety_policy.is_some());

    let renamed = store
        .create_parameter_renamed_tool_route(
            instance_id,
            "renamed",
            Some("renamed_simple"),
            &[("message", "text")],
        )
        .await
        .unwrap();
    assert_eq!(renamed.arguments[0].original_name, "message");
    assert_eq!(renamed.arguments[0].new_name.as_deref(), Some("text"));

    let validated = store
        .create_validated_tool_route(
            instance_id,
            "validated",
            None,
            &[(
                "message",
                serde_json::json!({"type": "string", "minLength": 1}),
            )],
        )
        .await
        .unwrap();
    assert_eq!(
        validated.common.display_name.as_deref(),
        Some("validated_validated")
    );
    assert!(validated.arguments[0].validation_schema.is_some());
    assert_eq!(store.list_tool_routes().await.unwrap().len(), 3);

    std::fs::remove_file(path).ok();
}

#[tokio::test]
async fn context_tool_visibility_reapplies_after_tool_refresh() {
    let path = temp_config_path();
    let store = MCPStore::setup(Some(&path)).unwrap();
    store.add_service("svc", stdio_config()).await.unwrap();
    let instance_id = store_instance_id("svc");
    install_registry_tools(
        &store,
        instance_id,
        vec![registry_tool("alpha"), registry_tool("beta")],
    )
    .await;

    store
        .set_context_tool_visibility(instance_id, vec!["alpha".to_string()])
        .await
        .unwrap();
    // Unified model: tool refresh = rewrite the kv projection (primitive on the real connection path)
    install_registry_tools(
        &store,
        instance_id,
        vec![registry_tool("alpha"), registry_tool("gamma")],
    )
    .await;

    let policy = crate::agent::tool_visibility::EffectiveToolPolicy::resolve(&store, instance_id)
        .await
        .unwrap();
    assert_eq!(
        policy
            .available
            .iter()
            .map(|tool| tool.tool_name.as_str())
            .collect::<Vec<_>>(),
        vec!["alpha"]
    );
    assert_eq!(
        policy
            .removed
            .iter()
            .map(|tool| tool.tool_name.as_str())
            .collect::<Vec<_>>(),
        vec!["gamma"]
    );
    assert!(policy.stale.is_empty());

    install_registry_tools(&store, instance_id, vec![registry_tool("gamma")]).await;
    let policy = crate::agent::tool_visibility::EffectiveToolPolicy::resolve(&store, instance_id)
        .await
        .unwrap();
    assert!(policy.available.is_empty());
    assert_eq!(
        policy
            .removed
            .iter()
            .map(|tool| tool.tool_name.as_str())
            .collect::<Vec<_>>(),
        vec!["gamma"]
    );
    assert_eq!(policy.stale, vec!["alpha"]);

    store
        .clear_context_tool_visibility(instance_id)
        .await
        .unwrap();
    let policy = crate::agent::tool_visibility::EffectiveToolPolicy::resolve(&store, instance_id)
        .await
        .unwrap();
    assert_eq!(
        policy
            .available
            .iter()
            .map(|tool| tool.tool_name.as_str())
            .collect::<Vec<_>>(),
        vec!["gamma"]
    );
    assert!(policy.removed.is_empty());
    assert!(policy.stale.is_empty());

    std::fs::remove_file(path).ok();
}

#[tokio::test]
async fn context_tool_visibility_filters_tools_per_instance() {
    let path = temp_config_path();
    let store = MCPStore::setup(Some(&path)).unwrap();
    store.add_service("svc", stdio_config()).await.unwrap();
    let instance_id = store_instance_id("svc");
    install_registry_tools(
        &store,
        instance_id,
        vec![registry_tool("alpha"), registry_tool("beta")],
    )
    .await;

    let state = store
        .set_context_tool_visibility(instance_id, vec!["alpha".to_string()])
        .await
        .unwrap();
    assert_eq!(state.instance_id, instance_id);
    assert_eq!(state.service_name, "svc");
    assert_eq!(state.scope, store_scope());
    assert_eq!(state.tools.len(), 1);
    assert_eq!(state.tools[0].tool_name, "alpha");

    let available = store
        .list_tool_entries_for_instance_with_filter(instance_id, ToolVisibilityFilter::Available)
        .await
        .unwrap();
    assert_eq!(available.len(), 1);
    assert_eq!(available[0].tool_name, "alpha");
    assert_eq!(
        store
            .list_tools_scoped(&store_scope())
            .await
            .unwrap()
            .iter()
            .filter_map(|tool| tool.get("tool_name").and_then(serde_json::Value::as_str))
            .collect::<Vec<_>>(),
        vec!["alpha"]
    );
    store
        .ensure_context_tool_allowed(instance_id, "alpha")
        .await
        .unwrap();
    assert!(matches!(
        store.ensure_context_tool_allowed(instance_id, "beta").await,
        Err(error) if error.code() == crate::error::FailureCode::ToolNotAvailable
    ));
    assert!(matches!(
        store
            .call_tool(instance_id, "beta", serde_json::json!({}))
            .await,
        Err(error) if error.code() == crate::error::FailureCode::ToolNotAvailable
    ));

    let stale_state = store
        .set_context_tool_visibility(
            instance_id,
            vec!["alpha".to_string(), "removed".to_string()],
        )
        .await
        .unwrap();
    assert_eq!(
        stale_state
            .tools
            .iter()
            .map(|tool| tool.tool_name.as_str())
            .collect::<Vec<_>>(),
        vec!["alpha", "removed"]
    );
    let policy = crate::agent::tool_visibility::EffectiveToolPolicy::resolve(&store, instance_id)
        .await
        .unwrap();
    assert_eq!(policy.available.len(), 1);
    assert_eq!(policy.removed.len(), 1);
    assert_eq!(policy.stale, vec!["removed"]);

    let removed = store
        .list_tool_entries_for_instance_with_filter(instance_id, ToolVisibilityFilter::Removed)
        .await
        .unwrap();
    assert_eq!(removed.len(), 1);
    assert_eq!(removed[0].tool_name, "beta");

    store
        .clear_context_tool_visibility(instance_id)
        .await
        .unwrap();
    let restored = store
        .list_tool_entries_for_instance_with_filter(instance_id, ToolVisibilityFilter::Available)
        .await
        .unwrap();
    assert_eq!(restored.len(), 2);

    std::fs::remove_file(path).ok();
}

#[tokio::test]
async fn tool_preferences_are_stored_by_instance_and_tool() {
    let path = temp_config_path();
    let store = MCPStore::setup(Some(&path)).unwrap();
    store.add_service("svc", stdio_config()).await.unwrap();
    let instance_id = store_instance_id("svc");
    install_registry_tools(&store, instance_id, vec![registry_tool("echo")]).await;

    let state = store
        .set_tool_preference(
            instance_id,
            "echo",
            "return_direct",
            serde_json::json!(true),
        )
        .await
        .unwrap();
    assert_eq!(state.context_key, "store");
    assert_eq!(state.instance_id, instance_id);
    assert_eq!(state.service_name, "svc");
    assert_eq!(state.scope, store_scope());
    assert_eq!(state.tool_name, "echo");
    assert_eq!(state.preferences["return_direct"], true);
    assert!(store
        .kv()
        .get_state("tool_preferences", &format!("store:{instance_id}:echo"),)
        .await
        .unwrap()
        .is_some());

    assert_eq!(
        store
            .get_tool_preference(instance_id, "echo", "return_direct")
            .await
            .unwrap(),
        Some(serde_json::json!(true))
    );
    store
        .set_tool_preference(
            instance_id,
            "echo",
            "adapter",
            serde_json::json!("langchain"),
        )
        .await
        .unwrap();
    let remaining = store
        .clear_tool_preference(instance_id, "echo", "return_direct")
        .await
        .unwrap()
        .unwrap();
    assert!(remaining.preferences.get("return_direct").is_none());
    assert_eq!(remaining.preferences["adapter"], "langchain");

    assert!(store
        .clear_tool_preference(instance_id, "echo", "adapter")
        .await
        .unwrap()
        .is_none());
    assert!(store
        .get_tool_preferences(instance_id, "echo")
        .await
        .unwrap()
        .is_none());

    std::fs::remove_file(path).ok();
}

#[tokio::test]
async fn connect_service_failure_uses_default_no_restart_policy() {
    let path = temp_config_path();
    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: Some(path.clone()),
        store: Some(JsonStoreConfig::memory()),
        namespace: Some("test-connect-failure-status".to_string()),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();
    store
        .add_service("broken", broken_stdio_config())
        .await
        .unwrap();

    let err = store
        .connect_service(store_instance_id("broken"))
        .await
        .unwrap_err();
    assert!(matches!(
        &err,
        error if error.code().category()
            == crate::error::FailureCategory::Connection
    ));
    let state = store
        .kernel
        .control
        .state
        .get(store_instance_id("broken"))
        .await
        .unwrap()
        .unwrap();
    let service = store
        .find_instance(store_instance_id("broken"))
        .await
        .unwrap();

    assert!(
        err.to_string().contains("connection_")
            || matches!(
                &err,
                error if error.code().category()
                    == crate::error::FailureCategory::Connection
            )
    );
    assert_eq!(state.phase, crate::state::RuntimePhase::Stopped);
    assert_eq!(state.health, crate::state::HealthState::Unhealthy);
    assert!(matches!(
        state.recovery,
        crate::state::RecoveryState::Exhausted { attempts: 1 }
    ));
    assert!(state.failure.is_some());
    assert_eq!(service.applied_config_revision, None);
    assert!(store
        .kv()
        .get_entity(
            "service_instances",
            &store_instance_id("broken").to_string(),
        )
        .await
        .unwrap()
        .unwrap()["applied_config_revision"]
        .is_null());

    std::fs::remove_file(path).ok();
}

/// The connect timeout is enforced from outside the handshake, and the
/// service list is a read view: it answers while the handshake is still
/// pending instead of waiting for it.
#[tokio::test]
async fn connect_service_times_out_hanging_stdio_startup() {
    let fixture_dir =
        std::env::temp_dir().join(format!("mcpstore-connect-timeout-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&fixture_dir).unwrap();
    let path = fixture_dir.join("mcp.json").to_string_lossy().to_string();
    let app_path = fixture_dir.join("config.toml");
    std::fs::write(
        &app_path,
        "[health_check]\nstartup_timeout = 2\nstartup_hard_timeout = 2\n",
    )
    .unwrap();
    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: Some(path.clone()),
        store: Some(JsonStoreConfig::memory()),
        namespace: Some("test-connect-timeout-status".to_string()),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();
    store
        .add_service(
            "hanging",
            config_with_lifecycle(
                hanging_stdio_config(),
                None,
                Some(crate::config::RestartPolicy {
                    kind: crate::config::RestartPolicyKind::OnFailure,
                    max_retries: None,
                }),
            ),
        )
        .await
        .unwrap();

    let connect = tokio::spawn({
        let store = store.clone();
        async move { store.connect_service(store_instance_id("hanging")).await }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    let services = tokio::time::timeout(
        Duration::from_millis(500),
        store.list_services_scoped(&ScopeRef::Store),
    )
    .await
    .expect("the service list waited for the connecting instance")
    .unwrap();
    assert!(
        !connect.is_finished(),
        "the handshake ended before the list was read"
    );
    let hanging = services
        .iter()
        .find(|row| row["service_name"] == "hanging")
        .unwrap();
    assert!(hanging["mcp"].is_null(), "{hanging}");

    let err = connect.await.unwrap().unwrap_err().to_string();
    let state = store
        .kernel
        .control
        .state
        .get(store_instance_id("hanging"))
        .await
        .unwrap()
        .unwrap();

    assert!(
        err.contains("connection to service hanging timed out after 2s"),
        "{err}"
    );
    assert_eq!(state.phase, crate::state::RuntimePhase::Stopped);
    assert_eq!(state.health, crate::state::HealthState::Unhealthy);
    assert!(matches!(
        state.recovery,
        crate::state::RecoveryState::Waiting { attempt: 1, .. }
    ));

    std::fs::remove_dir_all(fixture_dir).ok();
}

#[tokio::test]
async fn automatic_retry_respects_backoff_and_enters_half_open_when_due() {
    let path = temp_config_path();
    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: Some(path.clone()),
        store: Some(JsonStoreConfig::memory()),
        namespace: Some("test-retry-backoff".to_string()),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();
    store
        .add_service(
            "broken",
            broken_stdio_config_with_restart_policy(crate::config::RestartPolicy {
                kind: crate::config::RestartPolicyKind::OnFailure,
                max_retries: None,
            }),
        )
        .await
        .unwrap();
    store
        .connect_service(store_instance_id("broken"))
        .await
        .unwrap_err();

    let blocked = store
        .connect_service_internal(store_instance_id("broken"), true)
        .await
        .unwrap_err()
        .to_string();
    assert!(blocked.contains("backoff active"));

    let state = store
        .kernel
        .control
        .state
        .get(store_instance_id("broken"))
        .await
        .unwrap()
        .unwrap();
    let attempt = match state.recovery {
        crate::state::RecoveryState::Waiting { attempt, .. } => attempt,
        other => panic!("expected waiting recovery, got {other:?}"),
    };
    let transitioned = store
        .kernel
        .control
        .state
        .dispatch(
            store_instance_id("broken"),
            crate::state::ServiceStateEvent::RecoveryProbeStarted { attempt },
            MCPStore::now_timestamp(),
        )
        .await
        .unwrap();
    assert!(matches!(
        transitioned.recovery,
        crate::state::RecoveryState::Probing { .. }
    ));

    std::fs::remove_file(path).ok();
}

#[tokio::test]
async fn manual_startup_policy_blocks_implicit_connect() {
    let path = temp_config_path();
    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: Some(path.clone()),
        store: Some(JsonStoreConfig::memory()),
        namespace: Some("test-manual-startup-policy".to_string()),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();
    store
        .add_service(
            "manual",
            stdio_config_with_lifecycle(Some(crate::config::StartupPolicy::Manual), None),
        )
        .await
        .unwrap();

    let err = store
        .ensure_instance_connected(store_instance_id("manual"))
        .await
        .unwrap_err()
        .to_string();

    assert!(err.contains("startup_policy=manual"));
    assert!(
        !store
            .kernel
            .execution
            .pool
            .is_connected(store_instance_id("manual"))
            .await
    );

    std::fs::remove_file(path).ok();
}

#[tokio::test]
async fn on_failure_max_retries_caps_lifecycle_restart_attempts() {
    let path = temp_config_path();
    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: Some(path.clone()),
        store: Some(JsonStoreConfig::memory()),
        namespace: Some("test-on-failure-max-retries".to_string()),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();
    store
        .add_service(
            "broken",
            broken_stdio_config_with_restart_policy(crate::config::RestartPolicy {
                kind: crate::config::RestartPolicyKind::OnFailure,
                max_retries: Some(1),
            }),
        )
        .await
        .unwrap();

    store
        .connect_service(store_instance_id("broken"))
        .await
        .unwrap_err();
    let first = store
        .kernel
        .control
        .state
        .get(store_instance_id("broken"))
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        first.recovery,
        crate::state::RecoveryState::Waiting { attempt: 1, .. }
    ));

    store
        .kernel
        .control
        .state
        .dispatch(
            store_instance_id("broken"),
            crate::state::ServiceStateEvent::RecoveryProbeStarted { attempt: 1 },
            MCPStore::now_timestamp(),
        )
        .await
        .unwrap();
    store
        .connect_service_internal(store_instance_id("broken"), true)
        .await
        .unwrap_err();
    let second = store
        .kernel
        .control
        .state
        .get(store_instance_id("broken"))
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        second.recovery,
        crate::state::RecoveryState::Exhausted { attempts: 2 }
    ));

    std::fs::remove_file(path).ok();
}

#[tokio::test]
async fn oauth_service_state_and_api_response_do_not_expose_secrets() {
    let path = temp_config_path();
    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: Some(path.clone()),
        store: Some(JsonStoreConfig::memory()),
        namespace: Some("test-oauth-status-projection".to_string()),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();
    store
        .add_service("protected", oauth_http_config())
        .await
        .unwrap();
    let instance_id = store_instance_id("protected");

    assert_eq!(
        store.auth_status(instance_id).await,
        crate::auth::AuthStatus::Unauthenticated
    );
    let response = store.service_info_scoped(instance_id).await.unwrap();
    let response = serde_json::to_string(&response).unwrap();
    for secret in [
        "access-secret-value",
        "refresh-secret-value",
        "client-secret-value",
        "pkce-secret-value",
        "csrf-secret-value",
    ] {
        assert!(!response.contains(secret));
    }

    store
        .kernel
        .control
        .auth
        .set_status(instance_id, crate::auth::AuthStatus::Authenticated)
        .await;
    store.remove_service("protected").await.unwrap();
    assert!(store
        .kernel
        .control
        .state
        .get(instance_id)
        .await
        .unwrap()
        .is_none());

    std::fs::remove_file(path).ok();
}

/// A connect failure reaches the reader through its message, so it has to
/// name the service: the instance id means nothing in a service card. The
/// grant makes the connect prepare OAuth first, and the credential that is
/// not stored fails that preparation at once.
#[tokio::test]
async fn connect_failure_message_names_the_service_not_the_instance() {
    let path = temp_config_path();
    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: Some(path.clone()),
        store: Some(JsonStoreConfig::memory()),
        namespace: Some("test-connect-failure-name".to_string()),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();
    let mut config = oauth_http_config();
    config.url = Some("http://127.0.0.1:1/protected".to_string());
    config.auth = serde_json::from_value(serde_json::json!({
        "type": "oauth_client_credentials",
        "client_id": "client-1"
    }))
    .unwrap();
    store.add_service("named", config).await.unwrap();
    let instance_id = store_instance_id("named");

    let err = store
        .connect_service(instance_id)
        .await
        .unwrap_err()
        .to_string();

    assert!(
        err.contains("OAuth preparation failed for service named:"),
        "{err}"
    );
    assert!(!err.contains(&instance_id.to_string()), "{err}");

    std::fs::remove_file(path).ok();
}

#[tokio::test]
async fn authorization_callback_uri_only_exposes_authorization_code_redirect_uri() {
    let path = temp_config_path();
    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: Some(path.clone()),
        store: Some(JsonStoreConfig::memory()),
        namespace: Some("test-oauth-callback-uri".to_string()),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();
    store
        .add_service("protected", oauth_http_config())
        .await
        .unwrap();
    store.add_service("plain", stdio_config()).await.unwrap();

    assert_eq!(
        store
            .authorization_callback_uri(store_instance_id("protected"))
            .await
            .unwrap()
            .as_deref(),
        Some("http://127.0.0.1:8787/oauth/callback")
    );
    assert_eq!(
        store
            .authorization_callback_uri(store_instance_id("plain"))
            .await
            .unwrap(),
        None
    );

    std::fs::remove_file(path).ok();
}

#[tokio::test]
async fn auth_required_does_not_enter_retry_or_circuit_breaker_state() {
    let path = temp_config_path();
    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: Some(path.clone()),
        store: Some(JsonStoreConfig::memory()),
        namespace: Some("test-auth-required-lifecycle".to_string()),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();
    store
        .add_service("protected", stdio_config())
        .await
        .unwrap();
    let instance_id = store_instance_id("protected");
    let required = crate::auth::AuthRequired {
        instance_id,
        flow: crate::auth::AuthFlow::AuthorizationCode,
        scopes: vec!["tools.read".to_string()],
    };
    let error = crate::error::Error::new(
        crate::error::FailureCode::ConnectionAuthRequired,
        required.to_string(),
    )
    .with_context(crate::error::ErrorContext::Auth { required });

    store.record_failure(instance_id, &error).await.unwrap();

    let state = store
        .kernel
        .control
        .state
        .get(instance_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(state.phase, crate::state::RuntimePhase::Stopped);
    assert_eq!(state.recovery, crate::state::RecoveryState::Idle);
    assert_eq!(state.failure, None);
    assert_eq!(
        store.auth_status(instance_id).await,
        crate::auth::AuthStatus::Unauthenticated
    );

    std::fs::remove_file(path).ok();
}

#[tokio::test]
async fn insufficient_scope_does_not_enter_retry_or_circuit_breaker_state() {
    let path = temp_config_path();
    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: Some(path.clone()),
        store: Some(JsonStoreConfig::memory()),
        namespace: Some("test-insufficient-scope-lifecycle".to_string()),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();
    store
        .add_service("protected", oauth_http_config())
        .await
        .unwrap();
    let instance_id = store_instance_id("protected");
    let error = crate::error::Error::new(
        crate::error::FailureCode::ConnectionScope,
        format!("insufficient OAuth scope for service instance {instance_id}"),
    )
    .with_context(crate::error::ErrorContext::Scope {
        instance_id,
        required_scope: Some("resources.read tools.call".to_string()),
    });

    store.record_failure(instance_id, &error).await.unwrap();

    let state = store
        .kernel
        .control
        .state
        .get(instance_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(state.phase, crate::state::RuntimePhase::Stopped);
    assert_eq!(state.recovery, crate::state::RecoveryState::Idle);
    assert_eq!(state.failure, None);
    assert_eq!(
        store.auth_status(instance_id).await,
        crate::auth::AuthStatus::ScopeUpgradeRequired
    );
    assert_eq!(
        store
            .auth_status_view(instance_id)
            .await
            .unwrap()
            .required_scope
            .as_deref(),
        Some("resources.read tools.call")
    );

    std::fs::remove_file(path).ok();
}

#[tokio::test]
async fn auth_status_view_reports_keyring_credentials_of_the_saved_grant() {
    let path = temp_config_path();
    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: Some(path.clone()),
        store: Some(JsonStoreConfig::memory()),
        namespace: Some("test-keyring-presence".to_string()),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();
    store
        .add_service("confidential", oauth_http_config())
        .await
        .unwrap();
    let instance_id = store_instance_id("confidential");
    let presence = || async {
        let view = store.auth_status_view(instance_id).await.unwrap();
        (view.client_secret_stored, view.private_key_stored)
    };

    assert_eq!(presence().await, (Some(false), Some(false)));

    store
        .save_oauth_client_secret(instance_id, "s3cret".to_string())
        .await
        .unwrap();
    store
        .save_oauth_private_key(instance_id, b"KEY".to_vec())
        .await
        .unwrap();
    assert_eq!(presence().await, (Some(true), Some(true)));

    store.clear_oauth_client_secret(instance_id).await.unwrap();
    store.clear_oauth_private_key(instance_id).await.unwrap();
    assert_eq!(presence().await, (Some(false), Some(false)));

    std::fs::remove_file(path).ok();
}

#[tokio::test]
async fn successful_health_check_records_canonical_health() {
    let path = temp_config_path();
    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: Some(path.clone()),
        store: Some(JsonStoreConfig::memory()),
        namespace: Some("test-health-observation".to_string()),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();
    store.add_service("svc", stdio_config()).await.unwrap();
    let instance_id = store_instance_id("svc");
    store
        .kernel
        .control
        .state
        .dispatch(
            instance_id,
            crate::state::ServiceStateEvent::StartRequested,
            MCPStore::now_timestamp(),
        )
        .await
        .unwrap();
    store
        .kernel
        .control
        .state
        .dispatch(
            instance_id,
            crate::state::ServiceStateEvent::TransportConnected,
            MCPStore::now_timestamp(),
        )
        .await
        .unwrap();

    let observed = store
        .record_health_check_result(instance_id, true, Some(12.0), None)
        .await
        .unwrap();

    assert_eq!(observed.health, crate::state::HealthState::Healthy);
    assert_eq!(observed.recovery, crate::state::RecoveryState::Idle);
    assert_eq!(observed.failure, None);
    assert_eq!(observed.health_metrics.latency_p95_ms, Some(12.0));
    assert_eq!(observed.health_metrics.latency_p99_ms, Some(12.0));

    std::fs::remove_file(path).ok();
}

#[tokio::test]
async fn export_instance_config_projects_third_party_config_without_mcpstore_extension() {
    let path = temp_config_path();
    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: Some(path.clone()),
        store: Some(JsonStoreConfig::memory()),
        namespace: Some("test-config-format-projection".to_string()),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();
    store
        .add_service(
            "svc",
            stdio_config_with_lifecycle(
                Some(crate::config::StartupPolicy::OnStoreStart),
                Some(crate::config::RestartPolicy {
                    kind: crate::config::RestartPolicyKind::OnFailure,
                    max_retries: Some(3),
                }),
            ),
        )
        .await
        .unwrap();

    let native = store.show_config().await.unwrap();
    assert!(native["mcpServers"]["svc"].get("_mcpstore").is_some());

    let claude = store
        .export_instance_config(
            store_instance_id("svc"),
            crate::config_formats::ConfigFormat::Claude,
        )
        .await
        .unwrap();
    assert!(claude["mcpServers"]["svc"].get("_mcpstore").is_none());
    assert_eq!(
        claude["mcpServers"]["svc"]["command"],
        serde_json::json!("echo")
    );

    std::fs::remove_file(path).ok();
}

#[tokio::test]
async fn db_load_does_not_rewrite_cached_agent_relations() {
    let _shared_store = super::shared_store_test_guard().lock().await;
    let source_path = temp_config_path();
    let source = MCPStore::setup_with_options(StoreOptions {
        config_path: Some(source_path.clone()),
        store: Some(JsonStoreConfig::memory()),
        namespace: Some(format!("test-db-load-seed-{}", uuid::Uuid::new_v4())),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();
    source
        .add_service("svc", agent_only_config("agent-a"))
        .await
        .unwrap();
    let relation_before = source
        .kv()
        .get_relation("agent_instances", "agent-a")
        .await
        .unwrap()
        .unwrap();

    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: None,
        store: Some(JsonStoreConfig::shared_memory()),
        namespace: Some(format!("test-db-load-readonly-{}", uuid::Uuid::new_v4())),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();
    copy_cache_snapshot(&source, &store).await;

    store.load_from_db().await.unwrap();

    let relation_after = store
        .kv()
        .get_relation("agent_instances", "agent-a")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(relation_after, relation_before);

    std::fs::remove_file(source_path).ok();
}

#[tokio::test]
async fn service_state_and_list_expose_stdio_process_resources() {
    let path = temp_config_path();
    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: Some(path.clone()),
        store: Some(JsonStoreConfig::memory()),
        namespace: Some(format!("proc-res-{}", uuid::Uuid::new_v4())),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("satellite/cli/tests/fixtures/execution_mcp_server.py")
        .canonicalize()
        .unwrap();
    let config = {
        let mut config = stdio_config();
        config.command = Some("python3".to_string());
        config.args = vec![fixture.to_string_lossy().to_string()];
        config
    };
    store.add_service("proc-res", config).await.unwrap();
    let instance_id = store_instance_id("proc-res");
    store.connect_service(instance_id).await.unwrap();

    // State read: process block present, CPU window not yet established on
    // the first-ever sample.
    let state = store.service_state(instance_id).await.unwrap();
    let process = state
        .get("process")
        .expect("stdio service_state must carry a process block");
    assert!(process
        .get("pid")
        .and_then(serde_json::Value::as_u64)
        .is_some());
    assert!(
        process
            .get("rss_bytes")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0)
            > 0,
        "RSS must be non-zero: {process}"
    );
    assert_eq!(
        process
            .get("cpu_percent")
            .and_then(serde_json::Value::as_f64),
        None,
        "first sample has no CPU window yet"
    );

    // List rows carry the same enrichment.
    let services = store.list_services().await.unwrap();
    let row = services
        .iter()
        .find(|service| {
            service
                .get("service_name")
                .and_then(serde_json::Value::as_str)
                == Some("proc-res")
        })
        .expect("proc-res in list");
    assert!(
        row.get("process").is_some(),
        "list row must carry process block"
    );

    // HTTP services never report a process block.
    let http_config = ServerConfig {
        url: Some("http://127.0.0.1:9/mcp".to_string()),
        transport: Some("http".to_string()),
        ..ServerConfig::default()
    };
    store.add_service("http-svc", http_config).await.unwrap();
    let http_state = store
        .service_state(store_instance_id("http-svc"))
        .await
        .unwrap();
    assert!(
        http_state.get("process").is_none(),
        "HTTP service must not carry a process block"
    );

    // Disconnected stdio service: PID gone with the process.
    store.disconnect_service(instance_id).await.unwrap();
    let after = store.service_state(instance_id).await.unwrap();
    assert!(
        after.get("process").is_none(),
        "process block must disappear after disconnect"
    );

    std::fs::remove_file(path).ok();
}

#[tokio::test]
async fn embedded_tool_hot_path_baseline() {
    let path = temp_config_path();
    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: Some(path.clone()),
        store: Some(JsonStoreConfig::memory()),
        namespace: Some(format!("hot-path-{}", uuid::Uuid::new_v4())),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("satellite/cli/tests/fixtures/execution_mcp_server.py")
        .canonicalize()
        .unwrap();
    let config = {
        let mut config = stdio_config();
        config.command = Some("python3".to_string());
        config.args = vec![fixture.to_string_lossy().to_string()];
        config
    };
    store.add_service("hot-path", config).await.unwrap();
    let instance_id = store_instance_id("hot-path");
    store.connect_service(instance_id).await.unwrap();

    let warmup = 50;
    let measured = 1_000;
    for _ in 0..warmup {
        store
            .call_tool(instance_id, "noop", serde_json::json!({}))
            .await
            .unwrap();
    }
    let mut latency_ms = Vec::with_capacity(measured);
    for _ in 0..measured {
        let started_at = Instant::now();
        store
            .call_tool(instance_id, "noop", serde_json::json!({}))
            .await
            .unwrap();
        latency_ms.push(started_at.elapsed().as_secs_f64() * 1000.0);
    }
    let elapsed_ms = latency_ms.iter().sum::<f64>();
    let throughput = measured as f64 / (elapsed_ms / 1000.0);
    latency_ms.sort_by(f64::total_cmp);
    let percentile =
        |fraction: f64| latency_ms[((measured as f64 * fraction) as usize).min(measured - 1)];
    println!(
        "embedded tool baseline: calls={measured} p50={:.3}ms p95={:.3}ms throughput={throughput:.0}/s",
        percentile(0.50),
        percentile(0.95)
    );

    std::fs::remove_file(path).ok();
}

#[tokio::test]
async fn migration_hot_path_does_not_wait_for_snapshot_copy() {
    let path = temp_config_path();
    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: Some(path.clone()),
        store: Some(JsonStoreConfig::memory()),
        namespace: Some(format!("migration-hot-path-{}", uuid::Uuid::new_v4())),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();
    for index in 0..5_000 {
        store
            .kv()
            .put_entity(
                "clients",
                &format!("seed-{index}"),
                serde_json::json!({"index": index}),
            )
            .await
            .unwrap();
    }
    store.kv().reset_request_metrics();

    let writer_store = store.clone();
    let writer = async move {
        let mut max_ms = 0.0f64;
        for index in 0..200 {
            let started_at = Instant::now();
            writer_store
                .kv()
                .put_entity(
                    "clients",
                    &format!("live-{index}"),
                    serde_json::json!({"index": index}),
                )
                .await
                .unwrap();
            max_ms = max_ms.max(started_at.elapsed().as_secs_f64() * 1000.0);
            tokio::task::yield_now().await;
        }
        max_ms
    };
    let target = JsonStoreConfig::memory();
    let migration = store.swap_store(&target);
    let (max_write_ms, result) = tokio::join!(writer, migration);
    result.unwrap();

    let metrics = store.kv().request_metrics_snapshot();
    println!(
        "migration write pause: p50={:.3}ms p95={:.3}ms max={max_write_ms:.3}ms",
        metrics.p50_latency_ms.unwrap_or(0.0),
        metrics.p95_latency_ms.unwrap_or(0.0),
    );
    assert!(
        max_write_ms < 250.0,
        "ordinary writes must not wait for the full snapshot copy: {max_write_ms}ms"
    );

    std::fs::remove_file(path).ok();
}

#[tokio::test]
async fn tool_change_diff_reports_added_removed_and_updated_tools() {
    let old_tools = vec![
        crate::registry::ToolInfo {
            name: "keep".to_string(),
            title: None,
            description: "old description".to_string(),
            input_schema: serde_json::json!({"type": "object"}),
            output_schema: None,
            annotations: None,
            icons: None,
            meta: None,
        },
        crate::registry::ToolInfo {
            name: "remove".to_string(),
            title: None,
            description: String::new(),
            input_schema: serde_json::json!({"type": "object"}),
            output_schema: None,
            annotations: None,
            icons: None,
            meta: None,
        },
    ];
    let new_tools = vec![
        crate::registry::ToolInfo {
            name: "add".to_string(),
            title: None,
            description: String::new(),
            input_schema: serde_json::json!({"type": "object"}),
            output_schema: None,
            annotations: None,
            icons: None,
            meta: None,
        },
        crate::registry::ToolInfo {
            name: "keep".to_string(),
            title: None,
            description: "new description".to_string(),
            input_schema: serde_json::json!({"type": "object"}),
            output_schema: None,
            annotations: None,
            icons: None,
            meta: None,
        },
    ];

    let (added, removed, updated, count) =
        MCPStore::diff_tool_infos_for_test(&old_tools, &new_tools);

    assert_eq!(added, vec!["add"]);
    assert_eq!(removed, vec!["remove"]);
    assert_eq!(updated, vec!["keep"]);
    assert_eq!(count, 3);
}

mod scoped_contract {
    use super::*;

    use std::collections::HashMap;

    use serde_json::{json, Map, Value};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use crate::config::{McpStoreExtension, ScopeDeclarations, ScopeDescriptor};
    use crate::identity::{InstanceId, ScopeRef, ServiceInstanceKey};
    use crate::kv::models::ServiceDefinitionEntity;
    use crate::registry::{ConfigRevision, ToolInfo};
    use crate::{CreateSessionRequest, SessionToolSelection, ToolRoutePatch};

    fn temp_config_path() -> String {
        std::env::temp_dir()
            .join(format!("mcpstore-store-{}.json", uuid::Uuid::new_v4()))
            .to_string_lossy()
            .to_string()
    }

    fn store_options(path: Option<String>) -> StoreOptions {
        StoreOptions {
            config_path: path,
            store: Some(JsonStoreConfig::memory()),
            namespace: Some(format!("store-tests-{}", uuid::Uuid::new_v4())),
            diagnostics: None,
            panel: PanelRole::ControlPanel,
        }
    }

    fn store_scope() -> ScopeRef {
        ScopeRef::Store
    }

    fn agent_scope(agent_id: &str) -> ScopeRef {
        ScopeRef::Agent {
            agent_id: agent_id.to_string(),
        }
    }

    fn instance_id(service_name: &str, scope: ScopeRef) -> InstanceId {
        ServiceInstanceKey::new(service_name, scope).instance_id()
    }

    fn descriptor(config: Value) -> ScopeDescriptor {
        ScopeDescriptor {
            config: config.as_object().cloned().unwrap_or_default(),
            lifecycle: None,
            revision: 1,
            ..Default::default()
        }
    }

    fn native_config(scopes: ScopeDeclarations) -> ServerConfig {
        ServerConfig {
            url: None,
            command: Some("fixture-command".to_string()),
            args: vec!["--base".to_string()],
            env: HashMap::from([
                ("SHARED".to_string(), "base".to_string()),
                ("REMOVE_ME".to_string(), "base".to_string()),
            ]),
            headers: HashMap::from([
                ("x-shared".to_string(), "base".to_string()),
                ("x-remove".to_string(), "base".to_string()),
            ]),
            auth: Default::default(),
            auth_method: Default::default(),
            transport: Some("stdio".to_string()),
            working_dir: Some("/base".to_string()),
            description: Some("base definition".to_string()),
            mcpstore: Some(McpStoreExtension {
                scopes,
                lifecycle: None,
                handshake_mode: None,
                protocol_version: None,
                revision: 1,
                extra: Map::new(),
            }),
            extra: Map::from_iter([(
                "nested".to_string(),
                json!({
                    "shared": "base",
                    "remove": "base",
                    "keep": "base"
                }),
            )]),
        }
    }

    fn tool(name: &str) -> ToolInfo {
        ToolInfo {
            name: name.to_string(),
            title: None,
            description: format!("{name} description"),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "text": {"type": "string"},
                    "debug": {"type": "boolean"}
                },
                "required": ["text"]
            }),
            output_schema: None,
            annotations: None,
            icons: None,
            meta: None,
        }
    }

    async fn install_tool(store: &MCPStore, instance_id: InstanceId, tool_info: ToolInfo) {
        store
            .upsert_instance_tools_projection(instance_id, &[tool_info])
            .await
            .unwrap();
    }

    async fn spawn_openapi_auth_fixture() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buffer = vec![0; 8192];
                    let Ok(size) = socket.read(&mut buffer).await else {
                        return;
                    };
                    let request = String::from_utf8_lossy(&buffer[..size]);
                    let authorized = request
                        .lines()
                        .any(|line| line.eq_ignore_ascii_case("x-api-key: applied-secret"));
                    let first_line = request.lines().next().unwrap_or_default();
                    let transformed_body = request.contains(r#"{"text":"hello"}"#)
                        && !request.contains(r#""payload""#);
                    let (status, body) = if authorized
                        && (first_line.starts_with("GET /secure/items ")
                            || first_line.starts_with("POST /secure/items ")
                            || (first_line.starts_with("POST /echo ") && transformed_body))
                    {
                        ("200 OK", json!({"items": ["secured"], "received": true}))
                    } else {
                        ("401 Unauthorized", json!({"error": "unauthorized"}))
                    };
                    let body = body.to_string();
                    let response = format!(
                        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    socket.write_all(response.as_bytes()).await.ok();
                });
            }
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn third_party_config_materializes_one_store_instance() {
        let path = temp_config_path();
        let store = MCPStore::setup_with_options(store_options(Some(path.clone()))).unwrap();
        let mut config = native_config(ScopeDeclarations::default());
        config.mcpstore = None;

        store.add_service("svc", config).await.unwrap();

        let expected_id = instance_id("svc", store_scope());
        let instances = store.list_instances().await;
        assert_eq!(instances.len(), 1);
        assert_eq!(instances[0].instance_id, expected_id);
        assert_eq!(instances[0].scope, ScopeRef::Store);
        assert!(store
            .kv()
            .get_entity("service_definitions", "svc")
            .await
            .unwrap()
            .is_some());
        assert!(store
            .kv()
            .get_entity("service_instances", &expected_id.to_string())
            .await
            .unwrap()
            .is_some());

        let saved = store.show_config_entry().await.unwrap();
        let extension = saved.mcp_servers["svc"].mcpstore.as_ref().unwrap();
        assert!(extension.scopes.store.is_some());
        assert!(extension.scopes.agents.is_empty());

        std::fs::remove_file(path).ok();
    }

    #[tokio::test]
    async fn identical_effective_configs_still_create_isolated_scope_instances() {
        let path = temp_config_path();
        let scopes = ScopeDeclarations {
            store: Some(ScopeDescriptor::default()),
            agents: HashMap::from([
                ("agent-1".to_string(), ScopeDescriptor::default()),
                ("agent-2".to_string(), ScopeDescriptor::default()),
                ("agent-3".to_string(), ScopeDescriptor::default()),
            ]),
        };
        let store = MCPStore::setup_with_options(store_options(Some(path.clone()))).unwrap();
        store
            .add_service("svc", native_config(scopes))
            .await
            .unwrap();

        let store_id = instance_id("svc", store_scope());
        let agent_1_id = instance_id("svc", agent_scope("agent-1"));
        let agent_2_id = instance_id("svc", agent_scope("agent-2"));
        let agent_3_id = instance_id("svc", agent_scope("agent-3"));
        assert_eq!(store.list_instances().await.len(), 4);
        assert_ne!(store_id, agent_1_id);
        assert_ne!(store_id, agent_2_id);
        assert_ne!(store_id, agent_3_id);
        assert_ne!(agent_1_id, agent_2_id);
        assert_ne!(agent_1_id, agent_3_id);
        assert_ne!(agent_2_id, agent_3_id);

        let store_instance = store.find_instance(store_id).await.unwrap();
        let agent_1 = store.find_instance(agent_1_id).await.unwrap();
        let agent_2 = store.find_instance(agent_2_id).await.unwrap();
        let agent_3 = store.find_instance(agent_3_id).await.unwrap();
        assert_eq!(store_instance.effective_config, agent_1.effective_config);
        assert_eq!(store_instance.effective_config, agent_2.effective_config);
        assert_eq!(store_instance.effective_config, agent_3.effective_config);
        assert_eq!(agent_1.scope, agent_scope("agent-1"));
        assert_eq!(agent_2.scope, agent_scope("agent-2"));
        assert_eq!(agent_3.scope, agent_scope("agent-3"));

        let relation = store
            .kv()
            .get_relation("agent_instances", "agent-1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(relation["instances"][0]["instance_id"], json!(agent_1_id));
        assert_ne!(relation["instances"][0]["instance_id"], json!(agent_2_id));

        std::fs::remove_file(path).ok();
    }

    #[tokio::test]
    async fn instance_ids_ignore_config_changes_and_agent_declaration_order() {
        let first_path = temp_config_path();
        let second_path = temp_config_path();

        let mut first_agents = HashMap::new();
        first_agents.insert(
            "agent-1".to_string(),
            descriptor(json!({"env": {"AGENT": "one"}})),
        );
        first_agents.insert(
            "agent-2".to_string(),
            descriptor(json!({"env": {"AGENT": "two"}})),
        );
        let mut first_config = native_config(ScopeDeclarations {
            store: Some(ScopeDescriptor::default()),
            agents: first_agents,
        });
        first_config.command = Some("first-command".to_string());

        let mut second_agents = HashMap::new();
        second_agents.insert(
            "agent-2".to_string(),
            descriptor(json!({"env": {"AGENT": "changed-two"}})),
        );
        second_agents.insert(
            "agent-1".to_string(),
            descriptor(json!({"env": {"AGENT": "changed-one"}})),
        );
        let mut second_config = native_config(ScopeDeclarations {
            store: Some(descriptor(json!({"args": ["--store-changed"]}))),
            agents: second_agents,
        });
        second_config.command = Some("second-command".to_string());

        let first = MCPStore::setup_with_options(store_options(Some(first_path.clone()))).unwrap();
        first.add_service("svc", first_config).await.unwrap();
        let second =
            MCPStore::setup_with_options(store_options(Some(second_path.clone()))).unwrap();
        second.add_service("svc", second_config).await.unwrap();

        let mut first_ids = first
            .list_instances()
            .await
            .into_iter()
            .map(|instance| instance.instance_id)
            .collect::<Vec<_>>();
        let mut second_ids = second
            .list_instances()
            .await
            .into_iter()
            .map(|instance| instance.instance_id)
            .collect::<Vec<_>>();
        first_ids.sort();
        second_ids.sort();
        assert_eq!(first_ids, second_ids);
        let mut expected_ids = vec![
            instance_id("svc", store_scope()),
            instance_id("svc", agent_scope("agent-1")),
            instance_id("svc", agent_scope("agent-2")),
        ];
        expected_ids.sort();
        assert_eq!(first_ids, expected_ids);

        std::fs::remove_file(first_path).ok();
        std::fs::remove_file(second_path).ok();
    }

    #[tokio::test]
    async fn keep_alive_implies_desired_running_on_add() {
        // keep_alive=true: expect residency after add (desired=Running, maintained by the self-healing loop);
        // default (not OnStoreStart): desired=Stopped keeps the current state.
        let path = temp_config_path();
        let mut keep_alive_config = native_config(ScopeDeclarations::store_only());
        keep_alive_config.mcpstore.as_mut().unwrap().lifecycle =
            Some(crate::config::ServiceLifecycleConfig {
                startup_policy: None,
                restart_policy: None,
                keep_alive: Some(true),
            });
        let store = MCPStore::setup_with_options(store_options(Some(path.clone()))).unwrap();
        store.add_service("svc", keep_alive_config).await.unwrap();
        let state = store
            .kernel
            .control
            .state
            .get(instance_id("svc", store_scope()))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(state.desired, crate::state::DesiredState::Running);

        let mut lazy_config = native_config(ScopeDeclarations::store_only());
        lazy_config.mcpstore.as_mut().unwrap().lifecycle =
            Some(crate::config::ServiceLifecycleConfig {
                startup_policy: None,
                restart_policy: None,
                keep_alive: None,
            });
        store.add_service("lazy", lazy_config).await.unwrap();
        let lazy = store
            .kernel
            .control
            .state
            .get(instance_id("lazy", store_scope()))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(lazy.desired, crate::state::DesiredState::Stopped);

        std::fs::remove_file(path).ok();
    }

    #[tokio::test]
    async fn retry_state_is_isolated_between_sibling_instances() {
        let path = temp_config_path();
        let scopes = ScopeDeclarations {
            store: Some(ScopeDescriptor::default()),
            agents: HashMap::from([("agent-1".to_string(), ScopeDescriptor::default())]),
        };
        let mut config = native_config(scopes);
        config.command = Some("__mcpstore_missing_binary__".to_string());
        config.args.clear();
        config.mcpstore.as_mut().unwrap().lifecycle = Some(crate::config::ServiceLifecycleConfig {
            startup_policy: None,
            restart_policy: Some(crate::config::RestartPolicy {
                kind: crate::config::RestartPolicyKind::OnFailure,
                max_retries: None,
            }),
            keep_alive: None,
        });
        let store = MCPStore::setup_with_options(store_options(Some(path.clone()))).unwrap();
        store.add_service("svc", config).await.unwrap();

        let store_id = instance_id("svc", store_scope());
        let agent_id = instance_id("svc", agent_scope("agent-1"));
        store.connect_service(store_id).await.unwrap_err();

        let failed = store
            .kernel
            .control
            .state
            .get(store_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(failed.health, crate::state::HealthState::Unhealthy);
        assert!(matches!(
            failed.recovery,
            crate::state::RecoveryState::Waiting { attempt: 1, .. }
        ));
        assert!(failed.failure.is_some());

        let sibling = store
            .kernel
            .control
            .state
            .get(agent_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(sibling.desired, crate::state::DesiredState::Stopped);
        assert_eq!(sibling.phase, crate::state::RuntimePhase::Stopped);
        assert_eq!(sibling.health, crate::state::HealthState::Unknown);
        assert_eq!(sibling.recovery, crate::state::RecoveryState::Idle);
        assert_eq!(sibling.failure, None);

        std::fs::remove_file(path).ok();
    }

    #[tokio::test]
    async fn scope_route_recursively_merges_and_null_deletes_inherited_fields() {
        let path = temp_config_path();
        let agent = agent_scope("agent-1");
        let scopes = ScopeDeclarations {
            store: Some(ScopeDescriptor::default()),
            agents: HashMap::from([(
                "agent-1".to_string(),
                descriptor(json!({
                    "command": "agent-command",
                    "args": ["--agent"],
                    "env": {
                        "SHARED": "agent",
                        "REMOVE_ME": null,
                        "AGENT_ONLY": "yes"
                    },
                    "headers": {
                        "x-shared": "agent",
                        "x-remove": null
                    },
                    "workingDir": null,
                    "nested": {
                        "shared": "agent",
                        "remove": null,
                        "agent": "only"
                    }
                })),
            )]),
        };
        let store = MCPStore::setup_with_options(store_options(Some(path.clone()))).unwrap();
        store
            .add_service("svc", native_config(scopes))
            .await
            .unwrap();

        let effective = store
            .get_effective_config("svc", &agent)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(effective["command"], "agent-command");
        assert_eq!(effective["args"], json!(["--agent"]));
        assert_eq!(effective["env"]["SHARED"], "agent");
        assert_eq!(effective["env"]["AGENT_ONLY"], "yes");
        assert!(effective["env"].get("REMOVE_ME").is_none());
        assert_eq!(effective["headers"]["x-shared"], "agent");
        assert!(effective["headers"].get("x-remove").is_none());
        assert!(effective.get("workingDir").is_none());
        assert_eq!(effective["nested"]["shared"], "agent");
        assert_eq!(effective["nested"]["keep"], "base");
        assert_eq!(effective["nested"]["agent"], "only");
        assert!(effective["nested"].get("remove").is_none());

        std::fs::remove_file(path).ok();
    }

    #[tokio::test]
    async fn config_update_preserves_observed_state_and_applied_revision() {
        let path = temp_config_path();
        let scopes = ScopeDeclarations {
            store: Some(ScopeDescriptor::default()),
            agents: HashMap::from([(
                "agent-1".to_string(),
                descriptor(json!({"env": {"AGENT": "one"}})),
            )]),
        };
        let store = MCPStore::setup_with_options(store_options(Some(path.clone()))).unwrap();
        let original = native_config(scopes);
        store.add_service("svc", original.clone()).await.unwrap();

        let store_instance_id = instance_id("svc", store_scope());
        store
            .upsert_instance_tools_projection(store_instance_id, &[tool("echo")])
            .await
            .unwrap();
        store
            .mark_instance_applied(store_instance_id)
            .await
            .unwrap();

        let mut updated = original;
        updated.mcpstore = None;
        updated.command = Some("changed-command".to_string());
        updated.args = vec!["--changed".to_string()];
        store.update_service("svc", updated.clone()).await.unwrap();

        let instance = store.find_instance(store_instance_id).await.unwrap();
        assert_eq!(instance.tools, vec![tool("echo")]);
        assert_eq!(
            instance.applied_config_revision,
            Some(ConfigRevision {
                base_revision: 1,
                scope_revision: 1,
            })
        );
        assert_eq!(instance.config_revision.base_revision, 2);
        assert_eq!(instance.config_revision.scope_revision, 1);
        assert!(instance.restart_required());
        assert_eq!(instance.command.as_deref(), Some("changed-command"));

        let agent_instance_id = instance_id("svc", agent_scope("agent-1"));
        let agent_instance = store.find_instance(agent_instance_id).await.unwrap();
        assert_eq!(agent_instance.scope, agent_scope("agent-1"));
        assert_eq!(agent_instance.effective_config["env"]["AGENT"], "one");

        let definition = store
            .kernel
            .control
            .registry
            .find_definition("svc")
            .await
            .unwrap();
        assert!(definition.scopes.store.is_some());
        assert!(definition.scopes.agents.contains_key("agent-1"));
        assert_eq!(definition.base_revision, 2);

        store.update_service("svc", updated).await.unwrap();
        let unchanged = store
            .kernel
            .control
            .registry
            .find_definition("svc")
            .await
            .unwrap();
        assert_eq!(unchanged.base_revision, 2);
        assert!(unchanged.scopes.store.is_some());
        assert!(unchanged.scopes.agents.contains_key("agent-1"));

        std::fs::remove_file(path).ok();
    }

    #[tokio::test]
    async fn base_and_scope_updates_recompute_only_owned_instances() {
        let path = temp_config_path();
        let scopes = ScopeDeclarations {
            store: Some(ScopeDescriptor::default()),
            agents: HashMap::from([
                (
                    "agent-1".to_string(),
                    descriptor(json!({"env": {"AGENT": "one"}})),
                ),
                (
                    "agent-2".to_string(),
                    descriptor(json!({"env": {"AGENT": "two"}})),
                ),
            ]),
        };
        let store = MCPStore::setup_with_options(store_options(Some(path.clone()))).unwrap();
        let original = native_config(scopes);
        store.add_service("svc", original.clone()).await.unwrap();

        let store_id = instance_id("svc", store_scope());
        let agent_1_id = instance_id("svc", agent_scope("agent-1"));
        let agent_2_id = instance_id("svc", agent_scope("agent-2"));

        let mut updated = original;
        updated.mcpstore = None;
        updated.command = Some("changed-command".to_string());
        updated
            .env
            .insert("SHARED".to_string(), "changed-base".to_string());
        store.update_service("svc", updated).await.unwrap();

        let store_after_base = store.find_instance(store_id).await.unwrap();
        let agent_1_after_base = store.find_instance(agent_1_id).await.unwrap();
        let agent_2_after_base = store.find_instance(agent_2_id).await.unwrap();
        for instance in [&store_after_base, &agent_1_after_base, &agent_2_after_base] {
            assert_eq!(instance.command.as_deref(), Some("changed-command"));
            assert_eq!(instance.effective_config["env"]["SHARED"], "changed-base");
            assert_eq!(instance.config_revision.base_revision, 2);
            assert_eq!(instance.config_revision.scope_revision, 1);
        }
        assert_eq!(agent_1_after_base.effective_config["env"]["AGENT"], "one");
        assert_eq!(agent_2_after_base.effective_config["env"]["AGENT"], "two");

        store
            .declare_service_scope(
                "svc",
                &agent_scope("agent-1"),
                descriptor(json!({"env": {"AGENT": "changed-one"}})),
            )
            .await
            .unwrap();

        let agent_1_after_scope = store.find_instance(agent_1_id).await.unwrap();
        assert_eq!(agent_1_after_scope.config_revision.base_revision, 2);
        assert_eq!(agent_1_after_scope.config_revision.scope_revision, 2);
        assert_eq!(
            agent_1_after_scope.effective_config["env"]["AGENT"],
            "changed-one"
        );
        assert_eq!(
            store.find_instance(store_id).await.unwrap(),
            store_after_base
        );
        assert_eq!(
            store.find_instance(agent_2_id).await.unwrap(),
            agent_2_after_base
        );

        std::fs::remove_file(path).ok();
    }

    #[tokio::test]
    async fn config_update_rejects_mcpstore_extension() {
        let path = temp_config_path();
        let store = MCPStore::setup_with_options(store_options(Some(path.clone()))).unwrap();
        store
            .add_service("svc", native_config(ScopeDeclarations::store_only()))
            .await
            .unwrap();

        let error = store
            .update_service("svc", native_config(ScopeDeclarations::default()))
            .await
            .unwrap_err();

        assert!(error.to_string().contains("Use scope APIs"));
        let definition = store
            .kernel
            .control
            .registry
            .find_definition("svc")
            .await
            .unwrap();
        assert_eq!(definition.base_revision, 1);
        assert!(definition.scopes.store.is_some());

        std::fs::remove_file(path).ok();
    }

    #[tokio::test]
    async fn startup_preserves_canonical_stopped_state() {
        let path = temp_config_path();
        let store = MCPStore::setup_with_options(store_options(Some(path.clone()))).unwrap();
        store
            .add_service("svc", native_config(ScopeDeclarations::store_only()))
            .await
            .unwrap();
        let instance_id = instance_id("svc", store_scope());

        store
            .kernel
            .control
            .state
            .dispatch(
                instance_id,
                crate::state::ServiceStateEvent::StartRequested,
                40,
            )
            .await
            .unwrap();
        store
            .kernel
            .control
            .state
            .dispatch(
                instance_id,
                crate::state::ServiceStateEvent::TransportConnected,
                41,
            )
            .await
            .unwrap();
        store
            .kernel
            .control
            .state
            .dispatch(
                instance_id,
                crate::state::ServiceStateEvent::StopRequested,
                42,
            )
            .await
            .unwrap();
        let observed = store
            .kernel
            .control
            .state
            .dispatch(
                instance_id,
                crate::state::ServiceStateEvent::TransportStopped,
                43,
            )
            .await
            .unwrap();

        store
            .upsert_instance_tools_projection(instance_id, &[tool("echo")])
            .await
            .unwrap();
        store.mark_instance_applied(instance_id).await.unwrap();

        store.load_from_config().await.unwrap();

        let rebuilt = store
            .kernel
            .control
            .state
            .get(instance_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(rebuilt.desired, observed.desired);
        assert_eq!(rebuilt.phase, observed.phase);
        assert_eq!(rebuilt.health, observed.health);
        assert_eq!(rebuilt.recovery, observed.recovery);
        assert_eq!(rebuilt.auth, observed.auth);
        assert_eq!(rebuilt.tools, observed.tools);
        assert_eq!(rebuilt.failure, observed.failure);
        let instance = store.find_instance(instance_id).await.unwrap();
        // Unified model: the tool catalog is persistent kv business state, kept across restarts; applied reset to zero means
        // this process hasn't applied config yet
        assert_eq!(instance.tools.len(), 1);
        assert_eq!(instance.applied_config_revision, None);

        std::fs::remove_file(path).ok();
    }

    #[tokio::test]
    async fn connected_scope_policy_edit_survives_hydration_without_reconnect() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcp.json");
        let store =
            MCPStore::setup_with_options(store_options(Some(path.display().to_string()))).unwrap();
        let mut config = stdio_config();
        config.command = Some("python3".to_string());
        config.args = vec![format!(
            "{}/satellite/cli/tests/fixtures/execution_mcp_server.py",
            env!("CARGO_MANIFEST_DIR")
        )];
        store.add_service("fixture", config).await.unwrap();
        let scope = store_scope();
        let id = instance_id("fixture", scope.clone());
        store.connect_service(id).await.unwrap();
        let before = store.find_instance(id).await.unwrap();
        let state = store.kernel.control.state.get(id).await.unwrap().unwrap();
        let pid = store.service_state(id).await.unwrap()["process"]["pid"]
            .as_u64()
            .unwrap();

        let mut edit = store.get_service_scope_descriptor("fixture", &scope).await.unwrap().unwrap();
        let policy = json!({"startup_policy": "manual", "keep_alive": false});
        edit.lifecycle = Some(serde_json::from_value(policy.clone()).unwrap());
        store.declare_service_scope("fixture", &scope, edit).await.unwrap();
        store.load_from_db().await.unwrap();

        let after = store.find_instance(id).await.unwrap();
        assert!(!after.restart_required());
        assert_eq!(before.applied_config_revision, after.applied_config_revision);
        let runtime = store.kernel.control.state.get(id).await.unwrap().unwrap();
        assert_eq!(runtime.desired, state.desired);
        assert_eq!(runtime.phase, state.phase);
        assert_eq!(runtime.recovery, state.recovery);
        assert_eq!(runtime.tools, state.tools);
        assert_eq!(runtime.readiness, state.readiness);
        assert_eq!(
            store.service_state(id).await.unwrap()["process"]["pid"],
            pid
        );
        assert!(!store.call_tool(id, "noop", json!({})).await.unwrap().is_error);
        let persisted: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(
            persisted["mcpServers"]["fixture"]["_mcpstore"]["scopes"]["store"]["lifecycle"],
            policy
        );
        store.disconnect_service(id).await.unwrap();
        let error = store.call_tool(id, "noop", json!({})).await.unwrap_err();
        assert!(error.to_string().contains("startup_policy=manual"));
    }

    #[tokio::test]
    async fn declare_scope_owns_revision_and_only_increments_for_actual_changes() {
        let path = temp_config_path();
        let store = MCPStore::setup_with_options(store_options(Some(path.clone()))).unwrap();
        store
            .add_service("svc", native_config(ScopeDeclarations::store_only()))
            .await
            .unwrap();
        let scope = agent_scope("agent-1");

        let mut initial = descriptor(json!({"env": {"MODE": "agent"}}));
        initial.revision = 900;
        let instance_id = store
            .declare_service_scope("svc", &scope, initial.clone())
            .await
            .unwrap();
        assert_eq!(
            store
                .find_instance(instance_id)
                .await
                .unwrap()
                .config_revision
                .scope_revision,
            1
        );

        initial.revision = 901;
        store
            .declare_service_scope("svc", &scope, initial)
            .await
            .unwrap();
        assert_eq!(
            store
                .find_instance(instance_id)
                .await
                .unwrap()
                .config_revision
                .scope_revision,
            1
        );

        let mut changed = descriptor(json!({"env": {"MODE": "changed"}}));
        changed.revision = 1;
        store
            .declare_service_scope("svc", &scope, changed.clone())
            .await
            .unwrap();
        assert_eq!(
            store
                .find_instance(instance_id)
                .await
                .unwrap()
                .config_revision
                .scope_revision,
            2
        );

        changed.revision = u64::MAX;
        store
            .declare_service_scope("svc", &scope, changed)
            .await
            .unwrap();
        assert_eq!(
            store
                .find_instance(instance_id)
                .await
                .unwrap()
                .config_revision
                .scope_revision,
            2
        );

        let definition = store
            .kernel
            .control
            .registry
            .find_definition("svc")
            .await
            .unwrap();
        assert_eq!(definition.base_revision, 1);

        std::fs::remove_file(path).ok();
    }

    #[tokio::test]
    async fn openapi_runtime_uses_applied_config_until_explicit_restart() {
        let base_url = spawn_openapi_auth_fixture().await;
        let store = MCPStore::setup_with_options(store_options(None)).unwrap();
        let spec = json!({
            "openapi": "3.0.0",
            "info": {"title": "Secure Inventory", "version": "1.0.0"},
            "servers": [{"url": base_url}],
            "paths": {
                "/secure/items": {
                    "post": {
                        "operationId": "createSecureItem",
                        "requestBody": {
                            "required": true,
                            "content": {
                                "application/json": {
                                    "schema": {
                                        "type": "object",
                                        "properties": {"sku": {"type": "string"}},
                                        "required": ["sku"]
                                    }
                                }
                            }
                        },
                        "responses": {
                            "200": {
                                "description": "ok",
                                "content": {
                                    "application/json": {
                                        "schema": {"type": "object"}
                                    }
                                }
                            }
                        }
                    }
                }
            }
        });
        store
            .import_openapi_service_from_spec_with_options(
                "secure",
                "memory://secure",
                spec,
                crate::openapi::OpenApiImportOptions {
                    headers: HashMap::from([(
                        "x-api-key".to_string(),
                        "applied-secret".to_string(),
                    )]),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let instance_id = instance_id("secure", store_scope());
        store.restart_service(instance_id).await.unwrap();
        let connected = store.find_instance(instance_id).await.unwrap();
        assert_eq!(
            connected.applied_config_revision,
            Some(connected.config_revision)
        );
        assert_eq!(
            store
                .kv()
                .get_entity("service_instances", &instance_id.to_string())
                .await
                .unwrap()
                .unwrap()["applied_config_revision"],
            serde_json::to_value(connected.config_revision).unwrap()
        );
        let applied_before = store
            .kernel
            .runtime
            .applied_openapi_configs
            .read()
            .await
            .get(&instance_id)
            .cloned()
            .unwrap();
        assert_eq!(
            applied_before["headers"]["x-api-key"],
            json!("applied-secret")
        );
        assert!(
            !store
                .call_tool(
                    instance_id,
                    "createSecureItem",
                    json!({"body": {"sku": "sku-1"}}),
                )
                .await
                .unwrap()
                .is_error
        );

        let mut changed: ServerConfig = serde_json::from_value(
            store
                .get_definition_config("secure")
                .await
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        changed
            .headers
            .insert("x-api-key".to_string(), "pending-secret".to_string());
        changed.mcpstore.as_mut().unwrap().revision += 1;
        store
            .register_configured_definition("secure", &changed)
            .await
            .unwrap();

        let pending = store.find_instance(instance_id).await.unwrap();
        assert_eq!(
            store
                .kernel
                .control
                .state
                .get(instance_id)
                .await
                .unwrap()
                .unwrap()
                .phase,
            crate::state::RuntimePhase::Running
        );
        assert!(pending.restart_required());
        assert_eq!(
            store
                .kv()
                .get_entity("service_instances", &instance_id.to_string())
                .await
                .unwrap()
                .unwrap()["applied_config_revision"],
            serde_json::to_value(pending.applied_config_revision.unwrap()).unwrap()
        );
        assert_eq!(
            store
                .kernel
                .runtime
                .applied_openapi_configs
                .read()
                .await
                .get(&instance_id),
            Some(&applied_before)
        );
        assert!(
            !store
                .call_tool(
                    instance_id,
                    "createSecureItem",
                    json!({"body": {"sku": "sku-1"}}),
                )
                .await
                .unwrap()
                .is_error
        );

        store.restart_service(instance_id).await.unwrap();
        let restarted = store.find_instance(instance_id).await.unwrap();
        assert_eq!(
            restarted.applied_config_revision,
            Some(restarted.config_revision)
        );
        assert_eq!(
            store
                .kv()
                .get_entity("service_instances", &instance_id.to_string())
                .await
                .unwrap()
                .unwrap()["applied_config_revision"],
            serde_json::to_value(restarted.config_revision).unwrap()
        );
        let applied_after = store
            .kernel
            .runtime
            .applied_openapi_configs
            .read()
            .await
            .get(&instance_id)
            .cloned()
            .unwrap();
        assert_eq!(
            applied_after["headers"]["x-api-key"],
            json!("pending-secret")
        );
        assert!(
            store
                .call_tool(
                    instance_id,
                    "createSecureItem",
                    json!({"body": {"sku": "sku-1"}}),
                )
                .await
                .unwrap()
                .is_error
        );
    }

    #[tokio::test]
    async fn tool_route_and_disconnect_are_isolated_between_sibling_instances() {
        let base_url = spawn_openapi_auth_fixture().await;
        let store = MCPStore::setup_with_options(store_options(None)).unwrap();
        let spec = json!({
            "openapi": "3.0.0",
            "info": {"title": "Echo", "version": "1.0.0"},
            "servers": [{"url": base_url}],
            "paths": {
                "/echo": {
                    "post": {
                        "operationId": "echo",
                        "requestBody": {
                            "required": true,
                            "content": {
                                "application/json": {
                                    "schema": {
                                        "type": "object",
                                        "properties": {"text": {"type": "string"}},
                                        "required": ["text"]
                                    }
                                }
                            }
                        },
                        "responses": {
                            "200": {
                                "description": "ok",
                                "content": {
                                    "application/json": {
                                        "schema": {"type": "object"}
                                    }
                                }
                            }
                        }
                    }
                }
            }
        });
        store
            .import_openapi_service_from_spec_with_options(
                "echo-service",
                "memory://echo-service",
                spec,
                crate::openapi::OpenApiImportOptions {
                    headers: HashMap::from([(
                        "x-api-key".to_string(),
                        "applied-secret".to_string(),
                    )]),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let mut config: ServerConfig = serde_json::from_value(
            store
                .get_definition_config("echo-service")
                .await
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        let extension = config.mcpstore.as_mut().unwrap();
        extension.scopes.agents = HashMap::from([
            ("agent-1".to_string(), ScopeDescriptor::default()),
            ("agent-2".to_string(), ScopeDescriptor::default()),
        ]);
        store
            .register_configured_definition("echo-service", &config)
            .await
            .unwrap();

        let agent_1_id = instance_id("echo-service", agent_scope("agent-1"));
        let agent_2_id = instance_id("echo-service", agent_scope("agent-2"));
        store.connect_service(agent_1_id).await.unwrap();
        store.connect_service(agent_2_id).await.unwrap();
        store
            .set_tool_route(
                agent_1_id,
                "echo",
                ToolRoutePatch::default()
                    .with_display_name("say")
                    .rename_argument("body", "payload"),
            )
            .await
            .unwrap();

        let transformed = store
            .call_tool(agent_1_id, "say", json!({"payload": {"text": "hello"}}))
            .await
            .unwrap();
        assert!(!transformed.is_error);

        let error = store
            .call_tool(agent_2_id, "say", json!({"payload": {"text": "hello"}}))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("Tool 'say' not found"));

        let untouched = store
            .call_tool(agent_2_id, "echo", json!({"body": {"text": "hello"}}))
            .await
            .unwrap();
        assert!(!untouched.is_error);

        store.disconnect_service(agent_1_id).await.unwrap();
        let stopped = store
            .kernel
            .control
            .state
            .get(agent_1_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stopped.desired, crate::state::DesiredState::Stopped);
        assert_eq!(stopped.phase, crate::state::RuntimePhase::Stopped);
        let sibling = store
            .kernel
            .control
            .state
            .get(agent_2_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(sibling.desired, crate::state::DesiredState::Running);
        assert_eq!(sibling.phase, crate::state::RuntimePhase::Running);
        assert_eq!(sibling.health, crate::state::HealthState::Healthy);

        let sibling_call = store
            .call_tool(agent_2_id, "echo", json!({"body": {"text": "hello"}}))
            .await
            .unwrap();
        assert!(!sibling_call.is_error, "{sibling_call:?}");
    }

    #[tokio::test]
    async fn removing_store_scope_preserves_agent_scopes_and_definition() {
        let path = temp_config_path();
        let scopes = ScopeDeclarations {
            store: Some(ScopeDescriptor::default()),
            agents: HashMap::from([
                ("agent-1".to_string(), ScopeDescriptor::default()),
                ("agent-2".to_string(), ScopeDescriptor::default()),
            ]),
        };
        let store = MCPStore::setup_with_options(store_options(Some(path.clone()))).unwrap();
        store
            .add_service("svc", native_config(scopes))
            .await
            .unwrap();

        let store_id = instance_id("svc", store_scope());
        let agent_1_id = instance_id("svc", agent_scope("agent-1"));
        let agent_2_id = instance_id("svc", agent_scope("agent-2"));
        store
            .remove_service_scope("svc", &store_scope())
            .await
            .unwrap();

        assert!(store.find_instance(store_id).await.is_none());
        assert!(store.find_instance(agent_1_id).await.is_some());
        assert!(store.find_instance(agent_2_id).await.is_some());
        let definition = store
            .kernel
            .control
            .registry
            .find_definition("svc")
            .await
            .unwrap();
        assert!(definition.scopes.store.is_none());
        assert!(definition.scopes.agents.contains_key("agent-1"));
        assert!(definition.scopes.agents.contains_key("agent-2"));
        let config = store.kernel.control.config_manager.load_or_empty().unwrap();
        let config_scopes = config.mcp_servers["svc"].scopes();
        assert!(config_scopes.store.is_none());
        assert!(config_scopes.agents.contains_key("agent-1"));
        assert!(config_scopes.agents.contains_key("agent-2"));
        assert!(store
            .kv()
            .get_entity("service_instances", &store_id.to_string())
            .await
            .unwrap()
            .is_none());
        assert!(store
            .kv()
            .get_entity("service_instances", &agent_1_id.to_string())
            .await
            .unwrap()
            .is_some());
        assert!(store
            .kv()
            .get_entity("service_instances", &agent_2_id.to_string())
            .await
            .unwrap()
            .is_some());

        std::fs::remove_file(path).ok();
    }

    /// RR-03 · T03: unbinding an already-unbound scope must return the original
    /// business reason promptly, never the consumer's wait timeout.
    #[tokio::test]
    async fn repeat_unbind_returns_the_original_business_reason_without_a_consume_timeout() {
        let path = temp_config_path();
        let scopes = ScopeDeclarations {
            store: Some(ScopeDescriptor::default()),
            agents: HashMap::from([("agent-1".to_string(), ScopeDescriptor::default())]),
        };
        let store = MCPStore::setup_with_options(store_options(Some(path.clone()))).unwrap();
        store
            .add_service("svc", native_config(scopes))
            .await
            .unwrap();

        store
            .remove_service_scope("svc", &store_scope())
            .await
            .unwrap();

        let started = Instant::now();
        let error = store
            .remove_service_scope("svc", &store_scope())
            .await
            .unwrap_err();
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "repeat unbind stalled {:?}; the consume timeout masqueraded as the result",
            started.elapsed()
        );
        assert_eq!(error.code(), crate::error::FailureCode::ConfigConflict);
        assert!(
            error.message().contains("not declared"),
            "unexpected rejection: {error}"
        );
        // First unbind preserved the definition.
        assert!(store
            .kernel
            .control
            .registry
            .find_definition("svc")
            .await
            .is_some());

        std::fs::remove_file(path).ok();
    }

    /// RR-03 · T03: a deterministically rejected event ends immediately —
    /// nothing is left to replay, the outcome is queryable with the original
    /// reason, later valid operations still apply, and a restart does not
    /// revive the rejection.
    #[tokio::test]
    async fn rejected_unbind_event_terminates_replay_and_is_not_revived_on_restart() {
        let _shared_store = super::shared_store_test_guard().lock().await;
        let path = temp_config_path();
        let namespace = format!("feed-reject-{}", uuid::Uuid::new_v4());
        let options = |namespace: String| StoreOptions {
            config_path: Some(path.clone()),
            store: Some(JsonStoreConfig::shared_memory()),
            namespace: Some(namespace),
            panel: PanelRole::ControlPanel,
            ..StoreOptions::default()
        };
        let scopes = ScopeDeclarations {
            store: Some(ScopeDescriptor::default()),
            agents: HashMap::from([("agent-1".to_string(), ScopeDescriptor::default())]),
        };
        let store = MCPStore::setup_with_options(options(namespace.clone())).unwrap();
        store
            .add_service("svc", native_config(scopes))
            .await
            .unwrap();
        store
            .remove_service_scope("svc", &store_scope())
            .await
            .unwrap();
        let error = store
            .remove_service_scope("svc", &store_scope())
            .await
            .unwrap_err();
        assert_eq!(error.code(), crate::error::FailureCode::ConfigConflict);

        // Terminal rejection: nothing pending, outcome queryable with the
        // original business reason.
        let pending = store
            .kv()
            .get_all_entities_async("service_events")
            .await
            .unwrap();
        assert!(
            pending.is_empty(),
            "rejected event left in the replay queue: {pending:?}"
        );
        let failures = store
            .kv()
            .get_all_entities_async("service_event_failures")
            .await
            .unwrap();
        assert_eq!(failures.len(), 1, "rejection outcome not queryable");
        let record = failures.values().next().unwrap();
        assert_eq!(record["outcome"], "rejected");
        assert_eq!(record["service_name"], "svc");
        assert!(
            record["error_message"]
                .as_str()
                .unwrap()
                .contains("not declared"),
            "dead-letter lost the original reason: {record}"
        );

        // A later valid operation still applies.
        store
            .declare_service_scope(
                "svc",
                &agent_scope("agent-2"),
                ScopeDescriptor::default(),
            )
            .await
            .unwrap();
        assert!(store
            .kernel
            .control
            .registry
            .find_definition("svc")
            .await
            .unwrap()
            .scopes
            .agents
            .contains_key("agent-2"));

        // Restart: a fresh panel over the same store re-seeds from the flushed
        // file and finds nothing to replay — the rejection stays dead.
        drop(store);
        let restarted = MCPStore::setup_with_options(options(namespace)).unwrap();
        // The daemon's boot path: seed the registry from the flushed file.
        restarted.load_from_config().await.unwrap();
        let pending_after = restarted
            .kv()
            .get_all_entities_async("service_events")
            .await
            .unwrap();
        assert!(
            pending_after.is_empty(),
            "restart revived pending events: {pending_after:?}"
        );
        let definition = restarted
            .kernel
            .control
            .registry
            .find_definition("svc")
            .await
            .unwrap();
        assert!(definition.scopes.store.is_none());
        assert!(definition.scopes.agents.contains_key("agent-1"));
        assert!(definition.scopes.agents.contains_key("agent-2"));
        let failures_after = restarted
            .kv()
            .get_all_entities_async("service_event_failures")
            .await
            .unwrap();
        assert_eq!(failures_after.len(), 1);

        std::fs::remove_file(path).ok();
    }

    /// RR-03 · T03 (dashi 阻断二): a decided event must never execute again.
    /// Re-delivering the same key after the rejection — the crash window
    /// between the dead-letter write and the queue delete — is an idempotent
    /// cleanup, not a replay: the re-established binding survives.
    #[tokio::test]
    async fn redelivered_same_key_event_is_cleaned_up_never_replayed() {
        let _shared_store = super::shared_store_test_guard().lock().await;
        let path = temp_config_path();
        let namespace = format!("feed-redeliver-{}", uuid::Uuid::new_v4());
        let options = |namespace: String| StoreOptions {
            config_path: Some(path.clone()),
            store: Some(JsonStoreConfig::shared_memory()),
            namespace: Some(namespace),
            panel: PanelRole::ControlPanel,
            ..StoreOptions::default()
        };
        let scopes = ScopeDeclarations {
            store: Some(ScopeDescriptor::default()),
            agents: HashMap::new(),
        };
        let store = MCPStore::setup_with_options(options(namespace.clone())).unwrap();
        store
            .add_service("svc", native_config(scopes))
            .await
            .unwrap();
        store
            .remove_service_scope("svc", &store_scope())
            .await
            .unwrap();
        let error = store
            .remove_service_scope("svc", &store_scope())
            .await
            .unwrap_err();
        assert_eq!(error.code(), crate::error::FailureCode::ConfigConflict);

        // The dead letter carries the event key.
        let failures = store
            .kv()
            .get_all_entities_async("service_event_failures")
            .await
            .unwrap();
        assert_eq!(failures.len(), 1);
        let (event_key, record) = failures.into_iter().next().unwrap();

        // Re-bind Store, then re-deliver the exact same event key and payload
        // — the recovery state a crash between record-write and queue-delete
        // leaves behind.
        store
            .declare_service_scope("svc", &store_scope(), ScopeDescriptor::default())
            .await
            .unwrap();
        let store_id = instance_id("svc", store_scope());
        assert!(store.find_instance(store_id).await.is_some());
        let redelivered = serde_json::json!({
            "op": "remove_scope",
            "service_name": "svc",
            "scope": serde_json::to_value(store_scope()).unwrap(),
            "enqueued_unix_ms": chrono::Utc::now().timestamp_millis(),
        });
        store
            .kv()
            .put_entity("service_events", &event_key, redelivered)
            .await
            .unwrap();

        // The consumer sees the decided outcome and only cleans up.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let pending = store
                .kv()
                .get_all_entities_async("service_events")
                .await
                .unwrap();
            if pending.is_empty() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "re-delivered event never cleaned up: {pending:?}"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(
            store.find_instance(store_id).await.is_some(),
            "the re-delivered remove_scope replayed and deleted the re-established binding"
        );
        let failures_after = store
            .kv()
            .get_all_entities_async("service_event_failures")
            .await
            .unwrap();
        assert_eq!(failures_after.len(), 1, "the dead letter must survive");
        assert_eq!(
            failures_after.values().next().unwrap()["outcome"],
            record["outcome"],
            "the dead letter must not be overwritten by the re-delivery"
        );

        std::fs::remove_file(path).ok();
    }

    /// RR-03 · round 3 (dashi 阻断一): a decided rejection whose dead-letter
    /// write failed is stamped into the queued event. Recovery (later scans)
    /// may only backfill the dead letter and clean up — never re-execute the
    /// op, which would turn the original rejection into a legal removal and
    /// delete the binding the caller re-established meanwhile.
    #[tokio::test]
    async fn decided_rejection_survives_rebind_and_is_backfilled_never_replayed() {
        let _shared_store = super::shared_store_test_guard().lock().await;
        let path = temp_config_path();
        let namespace = format!("feed-backfill-{}", uuid::Uuid::new_v4());
        let options = |namespace: String| StoreOptions {
            config_path: Some(path.clone()),
            store: Some(JsonStoreConfig::shared_memory()),
            namespace: Some(namespace),
            panel: PanelRole::ControlPanel,
            ..StoreOptions::default()
        };
        let scopes = ScopeDeclarations {
            store: Some(ScopeDescriptor::default()),
            agents: HashMap::new(),
        };
        let store = MCPStore::setup_with_options(options(namespace.clone())).unwrap();
        store
            .add_service("svc", native_config(scopes))
            .await
            .unwrap();
        store
            .remove_service_scope("svc", &store_scope())
            .await
            .unwrap();
        let error = store
            .remove_service_scope("svc", &store_scope())
            .await
            .unwrap_err();
        assert_eq!(error.code(), crate::error::FailureCode::ConfigConflict);

        // Real rejection with its dead letter; keep the original key, reason
        // and timestamps.
        let failures = store
            .kv()
            .get_all_entities_async("service_event_failures")
            .await
            .unwrap();
        assert_eq!(failures.len(), 1);
        let (event_key, record) = failures.into_iter().next().unwrap();
        let original_reason = record["error_message"].as_str().unwrap().to_string();

        // Crash site: the dead-letter write failed and the decision was
        // stamped into the queue value instead. Drop the dead letter and
        // re-bind the Store scope first, THEN rebuild the stranded queue
        // state — the dangerous recovery ordering, where a scan arrives
        // after the caller re-established the binding (planting before the
        // re-bind would let a pre-fix replay hit the undeclared scope and
        // re-derive the same rejection, hiding the bug).
        store
            .kv()
            .delete_entity("service_event_failures", &event_key)
            .await
            .unwrap();
        store
            .declare_service_scope("svc", &store_scope(), ScopeDescriptor::default())
            .await
            .unwrap();
        let stamped = serde_json::json!({
            "op": "remove_scope",
            "service_name": "svc",
            "scope": serde_json::to_value(store_scope()).unwrap(),
            "enqueued_unix_ms": record["enqueued_unix_ms"].clone(),
            "outcome": "rejected",
            "error_code": record["error_code"].clone(),
            "error_message": original_reason,
            "attempts": 1,
            "finished_unix_ms": record["finished_unix_ms"].clone(),
        });
        store
            .kv()
            .put_entity("service_events", &event_key, stamped)
            .await
            .unwrap();
        let store_id = instance_id("svc", store_scope());
        assert!(store.find_instance(store_id).await.is_some());

        // Recovery: the stamped decision is backfilled and cleaned up; the op
        // never re-executes.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let pending = store
                .kv()
                .get_all_entities_async("service_events")
                .await
                .unwrap();
            if pending.is_empty() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "stamped rejection never recovered: {pending:?}"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(
            store.find_instance(store_id).await.is_some(),
            "the stamped rejection replayed and deleted the re-established binding"
        );
        let failures_after = store
            .kv()
            .get_all_entities_async("service_event_failures")
            .await
            .unwrap();
        assert_eq!(failures_after.len(), 1, "the dead letter was not backfilled");
        let backfilled = failures_after.values().next().unwrap().clone();
        assert_eq!(backfilled["outcome"], "rejected");
        assert_eq!(
            backfilled["error_message"].as_str().unwrap(),
            original_reason,
            "the backfilled dead letter lost the original reason"
        );

        // Idempotence: further scans leave the settled dead letter untouched.
        tokio::time::sleep(Duration::from_millis(1200)).await;
        let failures_settled = store
            .kv()
            .get_all_entities_async("service_event_failures")
            .await
            .unwrap();
        assert_eq!(failures_settled.len(), 1);
        assert_eq!(
            failures_settled.values().next().unwrap(),
            &backfilled,
            "the settled dead letter was overwritten"
        );

        std::fs::remove_file(path).ok();
    }

    /// RR-03 · round 3: legacy queue values written by an older binary carry
    /// failure bookkeeping (`last_error_code` + `attempts`) without a decided
    /// `outcome`. A deterministic rejection code, or a spent retry budget,
    /// means the event was already decided — promote it to the stamped form
    /// and recover (backfill + cleanup) without re-executing; anything else
    /// keeps the transient backoff.
    #[tokio::test]
    async fn legacy_queue_value_with_spent_budget_is_decided_not_replayed() {
        let _shared_store = super::shared_store_test_guard().lock().await;
        let path = temp_config_path();
        let namespace = format!("feed-legacy-{}", uuid::Uuid::new_v4());
        let options = |namespace: String| StoreOptions {
            config_path: Some(path.clone()),
            store: Some(JsonStoreConfig::shared_memory()),
            namespace: Some(namespace),
            panel: PanelRole::ControlPanel,
            ..StoreOptions::default()
        };
        let scopes = ScopeDeclarations {
            store: Some(ScopeDescriptor::default()),
            agents: HashMap::new(),
        };
        let store = MCPStore::setup_with_options(options(namespace.clone())).unwrap();
        store
            .add_service("svc", native_config(scopes))
            .await
            .unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        let scope_json = serde_json::to_value(store_scope()).unwrap();
        // Already-decided rejection in the old format: the backoff is long
        // spent, so an undecided consumer would re-execute the remove here.
        let legacy_rejected = serde_json::json!({
            "op": "remove_scope",
            "service_name": "svc",
            "scope": scope_json,
            "enqueued_unix_ms": now,
            "attempts": 1,
            "last_error_code": "config_conflict",
            "last_error_message": "scope store of svc is not declared",
            "next_attempt_unix_ms": now - 1000,
        });
        store
            .kv()
            .put_entity("service_events", "legacy-rejected", legacy_rejected)
            .await
            .unwrap();
        // Same shape, but the decision is budget exhaustion (transient code,
        // attempts at the cap).
        let legacy_exhausted = serde_json::json!({
            "op": "remove_scope",
            "service_name": "svc",
            "scope": scope_json,
            "enqueued_unix_ms": now,
            "attempts": 5,
            "last_error_code": "internal",
            "last_error_message": "kv write failed",
            "next_attempt_unix_ms": now - 1000,
        });
        store
            .kv()
            .put_entity("service_events", "legacy-exhausted", legacy_exhausted)
            .await
            .unwrap();

        // Both legacy values are decided (rejection code, spent budget): the
        // consumer promotes, backfills and cleans up — neither remove_scope
        // re-executes against the live binding.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let pending = store
                .kv()
                .get_all_entities_async("service_events")
                .await
                .unwrap();
            if pending.is_empty() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "legacy decided events never recovered: {pending:?}"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(
            store
                .kernel
                .control
                .registry
                .find_definition("svc")
                .await
                .unwrap()
                .scopes
                .store
                .is_some(),
            "a legacy decided event replayed and deleted the declared Store scope"
        );
        let failures = store
            .kv()
            .get_all_entities_async("service_event_failures")
            .await
            .unwrap();
        assert_eq!(failures.len(), 2, "both decisions must be backfilled");
        assert_eq!(failures["legacy-rejected"]["outcome"], "rejected");
        assert_eq!(
            failures["legacy-rejected"]["error_message"],
            "scope store of svc is not declared"
        );
        assert_eq!(failures["legacy-rejected"]["attempts"], 1);
        assert_eq!(failures["legacy-exhausted"]["outcome"], "exhausted");
        assert_eq!(failures["legacy-exhausted"]["error_code"], "internal");
        assert_eq!(failures["legacy-exhausted"]["attempts"], 5);

        std::fs::remove_file(path).ok();
    }

    /// RR-03 · round 4 (dashi P1, two live consumers): B holds a pre-decision
    /// snapshot of a remove_scope event while A executes it as a deterministic
    /// rejection and stamps the decision into the queue. Releasing B must not
    /// let its stale snapshot replay the unbind against the caller's
    /// re-established binding — the revision-CAS claim rejects the stale
    /// snapshot, the queued rejection survives, and the business unbind runs
    /// exactly twice (setup + the rejected attempt).
    #[tokio::test]
    async fn stale_consumer_snapshot_cannot_replay_a_decided_rejection() {
        use crate::kv::entity::event_faults as faults;
        use std::sync::atomic::Ordering::SeqCst;

        let _shared_store = super::shared_store_test_guard().lock().await;
        faults::reset();
        let path = temp_config_path();
        let namespace = format!("rr4-{}", uuid::Uuid::new_v4());
        let options = || StoreOptions {
            config_path: Some(path.clone()),
            store: Some(JsonStoreConfig::shared_memory()),
            namespace: Some(namespace.clone()),
            panel: PanelRole::ControlPanel,
            ..StoreOptions::default()
        };
        let a = MCPStore::setup_with_options(options()).unwrap();
        a.add_service(
            "svc",
            native_config(ScopeDeclarations {
                store: Some(ScopeDescriptor::default()),
                agents: HashMap::from([("agent-1".to_string(), ScopeDescriptor::default())]),
            }),
        )
        .await
        .unwrap();
        // Settle the happy path once (business unbind #1), leaving the scope
        // undeclared so the next remove is a deterministic rejection.
        a.remove_service_scope("svc", &store_scope()).await.unwrap();
        assert!(
            a.find_instance(instance_id("svc", store_scope()))
                .await
                .is_none()
        );
        // Second consumer over the same store; give its feed time to subscribe.
        let b = MCPStore::setup_with_options(options()).unwrap();
        faults::B.store(b.kv() as *const _ as usize, SeqCst);
        tokio::time::sleep(Duration::from_millis(40)).await;

        // Barrier: hold B's read delivery of the pending event, fail A's
        // dead-letter and bookkeeping writes, and run the rejection.
        faults::MODE.store(
            faults::FAIL_DL | faults::FAIL_BOOK | faults::HOLD_B,
            SeqCst,
        );
        let error = a
            .remove_service_scope("svc", &store_scope())
            .await
            .unwrap_err();
        assert_eq!(error.code(), crate::error::FailureCode::ConfigConflict);
        assert_eq!(
            faults::CALLS.load(SeqCst),
            2,
            "the rejection must be the second and last unbind"
        );
        assert_eq!(faults::HELD.load(SeqCst), 1, "B never read a pending value");
        let queue = a.kv().get_all_entities_async("service_events").await.unwrap();
        let (key, stamped) = queue.into_iter().next().unwrap();
        assert_eq!(stamped["outcome"], "rejected");
        assert_eq!(stamped["attempts"], 1);

        // The caller re-establishes a different binding while B still holds
        // its pre-decision snapshot.
        a.declare_service_scope(
            "svc",
            &store_scope(),
            descriptor(json!({"args": ["--rebound-rr4"]})),
        )
        .await
        .unwrap();

        // Release B. Its stale snapshot must lose the claim CAS, re-read the
        // stamped rejection and only backfill — never execute.
        faults::MODE.store(0, SeqCst);
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let pending = a.kv().get_all_entities_async("service_events").await.unwrap();
            if pending.is_empty() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "queue never drained: {pending:?}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(
            faults::CALLS.load(SeqCst),
            2,
            "the stale snapshot replayed the rejected unbind (third unbind)"
        );
        let binding = a
            .show_config_entry()
            .await
            .unwrap()
            .mcp_servers["svc"]
            .scopes();
        assert!(
            binding.store.is_some(),
            "the stale snapshot deleted the re-established binding"
        );
        assert_eq!(
            serde_json::to_value(&binding.store).unwrap()["config"]["args"][0],
            "--rebound-rr4"
        );
        assert!(binding.agents.contains_key("agent-1"));
        let failures = a
            .kv()
            .get_all_entities_async("service_event_failures")
            .await
            .unwrap();
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[&key]["outcome"], "rejected");
        assert_eq!(failures[&key]["error_message"], stamped["error_message"]);

        // Idempotence: further scans leave the settled state untouched.
        tokio::time::sleep(Duration::from_millis(1200)).await;
        assert_eq!(faults::CALLS.load(SeqCst), 2);
        assert!(
            a.find_instance(instance_id("svc", store_scope()))
                .await
                .is_some()
        );
        std::fs::remove_file(path).ok();
    }

    /// RR-03 · round 6 (P2-δ) + round 8 (F4): the decision stamp is the
    /// first durable step, claim-fenced. When its write fails transiently,
    /// the feed moves on and a detached task re-submits the SAME decided
    /// value against the SAME claim revision until it lands — the business
    /// op is never re-run, and the scan leaves the in-flight event alone.
    /// After the caller re-establishes a different binding and the fault
    /// clears, the holder's OWN verdict reaches durability: the event
    /// closes with the real rejection (original finish time), the rebind
    /// survives untouched, and the dead-letter record carries the business
    /// reason instead of an "outcome unknown" stale close.
    #[tokio::test]
    async fn decision_stamp_outage_lands_the_holders_verdict_without_replay() {
        use crate::kv::entity::event_faults as faults;
        use std::sync::atomic::Ordering::SeqCst;

        let _shared_store = super::shared_store_test_guard().lock().await;
        faults::reset();
        let path = temp_config_path();
        let namespace = format!("rr4-{}", uuid::Uuid::new_v4());
        let store = MCPStore::setup_with_options(StoreOptions {
            config_path: Some(path.clone()),
            store: Some(JsonStoreConfig::shared_memory()),
            namespace: Some(namespace),
            panel: PanelRole::ControlPanel,
            ..StoreOptions::default()
        })
        .unwrap();
        store
            .add_service(
                "svc",
                native_config(ScopeDeclarations {
                    store: Some(ScopeDescriptor::default()),
                    agents: HashMap::new(),
                }),
            )
            .await
            .unwrap();
        store
            .remove_service_scope("svc", &store_scope())
            .await
            .unwrap();

        // The decision stamp fails: the holder exits before the dead-letter
        // store is ever touched, and the in-memory decision dies with the
        // call frame.
        faults::MODE.store(faults::FAIL_STAMP, SeqCst);
        let error = store
            .remove_service_scope("svc", &store_scope())
            .await
            .unwrap_err();
        assert_eq!(error.code(), crate::error::FailureCode::Internal);
        assert!(faults::STAMP.load(SeqCst) >= 1);
        assert_eq!(
            faults::DL.load(SeqCst),
            0,
            "a failed decision stamp must short-circuit the dead-letter write"
        );
        let queue = store
            .kv()
            .get_all_entities_async("service_events")
            .await
            .unwrap();
        let (key, value) = queue.into_iter().next().unwrap();
        assert!(
            value.get("outcome").is_none(),
            "the undecided original must stay queued: {value:?}"
        );
        assert!(
            value.get("claim_unix_ms").is_some(),
            "execution must persist an identifiable processing state: {value:?}"
        );
        assert_eq!(
            faults::CALLS.load(SeqCst),
            2,
            "setup unbind plus the rejected attempt"
        );

        // The caller gives up (Internal), re-establishes a different binding.
        store
            .declare_service_scope(
                "svc",
                &store_scope(),
                descriptor(json!({"args": ["--rebound-rr4"]})),
            )
            .await
            .unwrap();
        faults::MODE.store(0, SeqCst);

        // Recovery: once the claim lease lapses, the premise (bindings
        // unchanged since the claim) no longer holds — the holder's rejection
        // (rejected, never replayed) is resubmitted, backfilled, and cleaned
        // up. Never re-execute against the new binding.
        let deadline = Instant::now() + Duration::from_secs(13);
        loop {
            let pending = store
                .kv()
                .get_all_entities_async("service_events")
                .await
                .unwrap();
            if pending.is_empty() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "the abandoned claim was never recovered: {pending:?}"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let binding = store
            .show_config_entry()
            .await
            .unwrap()
            .mcp_servers["svc"]
            .scopes();
        assert!(
            binding.store.is_some(),
            "the undecided replay deleted the re-established binding"
        );
        assert_eq!(
            serde_json::to_value(&binding.store).unwrap()["config"]["args"][0],
            "--rebound-rr4"
        );
        assert_eq!(
            faults::CALLS.load(SeqCst),
            2,
            "recovery replayed the undecided remove"
        );
        let failures = store
            .kv()
            .get_all_entities_async("service_event_failures")
            .await
            .unwrap();
        assert_eq!(failures.len(), 1);
        assert_eq!(
            failures[&key]["outcome"], "rejected",
            "the holder's own verdict must reach durability, not an outcome-unknown stale close"
        );
        std::fs::remove_file(path).ok();
    }

    /// RR-03 · round 6 (P2-δ, dispossessed holder): a holder parked between
    /// its in-memory decision and the decision stamp loses its claim to the
    /// recovery takeover (second consumer, lease lapse + re-bound premise,
    /// which closes the event stale). On release the dispossessed holder's
    /// stamp CAS must lose and it must exit WITHOUT touching the dead-letter
    /// store — the recovery decision stands, never overwritten by a stale
    /// in-memory verdict.
    #[tokio::test]
    async fn a_dispossessed_holder_never_overwrites_the_recovery_decision() {
        use crate::kv::entity::event_faults as faults;
        use std::sync::atomic::Ordering::SeqCst;

        let _shared_store = super::shared_store_test_guard().lock().await;
        faults::reset();
        let path = temp_config_path();
        let namespace = format!("rr4-{}", uuid::Uuid::new_v4());
        let options = || StoreOptions {
            config_path: Some(path.clone()),
            store: Some(JsonStoreConfig::shared_memory()),
            namespace: Some(namespace.clone()),
            panel: PanelRole::ControlPanel,
            ..StoreOptions::default()
        };
        let a = MCPStore::setup_with_options(options()).unwrap();
        a.add_service(
            "svc",
            native_config(ScopeDeclarations {
                store: Some(ScopeDescriptor::default()),
                agents: HashMap::new(),
            }),
        )
        .await
        .unwrap();
        // Happy unbind first (business call #1), leaving the next remove a
        // deterministic rejection.
        a.remove_service_scope("svc", &store_scope()).await.unwrap();
        // Second consumer over the same store; give its feed time to
        // subscribe.
        let b = MCPStore::setup_with_options(options()).unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;

        // Holder A executes the rejection, then parks before recording the
        // decision. Its caller waits on the (now stalled) event.
        faults::HOLD_UNBIND.store(1, SeqCst);
        let parked = Arc::clone(&a);
        let remover =
            tokio::spawn(async move { parked.remove_service_scope("svc", &store_scope()).await.ok() });
        let deadline = Instant::now() + Duration::from_secs(8);
        while faults::UNBIND_PARKED.load(SeqCst) == 0 {
            assert!(
                Instant::now() < deadline,
                "the holder never reached its pre-decision park"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(
            faults::CALLS.load(SeqCst),
            2,
            "the rejected unbind must have executed"
        );

        // The caller re-establishes a different binding while A still holds
        // its unrecorded verdict — inside the claim lease window.
        a.declare_service_scope(
            "svc",
            &store_scope(),
            descriptor(json!({"args": ["--rebound-delta"]})),
        )
        .await
        .unwrap();

        // Once the lease lapses, B takes over: premise mismatch (re-bound)
        // → close stale, backfill, clean up. B never re-executes.
        let mut key = String::new();
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let failures = a
                .kv()
                .get_all_entities_async("service_event_failures")
                .await
                .unwrap();
            if let Some((k, record)) = failures.into_iter().next() {
                assert_eq!(
                    record["outcome"], "stale",
                    "recovery must close the taken-over event stale: {record:?}"
                );
                key = k;
                break;
            }
            assert!(
                Instant::now() < deadline,
                "recovery never took over the parked holder's claim"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(
            a.kv()
                .get_all_entities_async("service_events")
                .await
                .unwrap()
                .is_empty(),
            "the stale-closed event must have left the queue"
        );

        // Release A. Its stamp CAS loses (the queue entity is gone) and it
        // must exit without writing anything.
        faults::HOLD_UNBIND.store(0, SeqCst);
        faults::MODE.store(0, SeqCst);
        remover.await.unwrap();
        tokio::time::sleep(Duration::from_millis(2500)).await;
        assert_eq!(
            faults::CALLS.load(SeqCst),
            2,
            "the dispossessed verdict must not re-execute the op"
        );
        assert_eq!(
            faults::DL.load(SeqCst),
            1,
            "only recovery may have written the dead-letter record"
        );
        let failures = a
            .kv()
            .get_all_entities_async("service_event_failures")
            .await
            .unwrap();
        assert_eq!(failures.len(), 1);
        assert_eq!(
            failures[&key]["outcome"], "stale",
            "the dispossessed holder overwrote the recovery decision"
        );
        let queue = a
            .kv()
            .get_all_entities_async("service_events")
            .await
            .unwrap();
        assert!(queue.is_empty(), "the queue must stay empty: {queue:?}");
        let binding = a
            .show_config_entry()
            .await
            .unwrap()
            .mcp_servers["svc"]
            .scopes();
        assert!(
            binding.store.is_some(),
            "the dispossessed verdict deleted the re-established binding"
        );
        assert_eq!(
            serde_json::to_value(&binding.store).unwrap()["config"]["args"][0],
            "--rebound-delta"
        );
        std::fs::remove_file(path).ok();
    }

    /// RR-03 · round 4 (dashi backfill storm): with the rejection's
    /// dead-letter write failing fast, per-key backfill backoff must keep the
    /// write pace bounded and leave scan time for an unrelated event that
    /// falls due during the fault — that event must complete while the fault
    /// is still on.
    #[tokio::test]
    async fn dead_letter_fault_does_not_starve_other_due_events() {
        use crate::kv::entity::event_faults as faults;
        use std::sync::atomic::Ordering::SeqCst;

        let _shared_store = super::shared_store_test_guard().lock().await;
        faults::reset();
        let path = temp_config_path();
        let namespace = format!("rr4-{}", uuid::Uuid::new_v4());
        let store = MCPStore::setup_with_options(StoreOptions {
            config_path: Some(path.clone()),
            store: Some(JsonStoreConfig::shared_memory()),
            namespace: Some(namespace),
            panel: PanelRole::ControlPanel,
            ..StoreOptions::default()
        })
        .unwrap();
        store
            .add_service(
                "svc",
                native_config(ScopeDeclarations {
                    store: Some(ScopeDescriptor::default()),
                    agents: HashMap::from([("agent-1".to_string(), ScopeDescriptor::default())]),
                }),
            )
            .await
            .unwrap();
        store
            .remove_service_scope("svc", &store_scope())
            .await
            .unwrap();

        // Decided rejection whose dead-letter write keeps failing.
        faults::MODE.store(faults::FAIL_DL, SeqCst);
        let error = store
            .remove_service_scope("svc", &store_scope())
            .await
            .unwrap_err();
        assert_eq!(error.code(), crate::error::FailureCode::ConfigConflict);
        store
            .declare_service_scope(
                "svc",
                &store_scope(),
                descriptor(json!({"args": ["--rebound-rr4"]})),
            )
            .await
            .unwrap();

        // An unrelated, still-in-budget event due 250ms from now.
        let start = chrono::Utc::now().timestamp_millis();
        store
            .kv()
            .put_entity(
                "service_events",
                "otherwise-valid",
                json!({
                    "op": "remove_scope",
                    "service_name": "svc",
                    "scope": serde_json::to_value(agent_scope("agent-1")).unwrap(),
                    "enqueued_unix_ms": start,
                    "attempts": 1,
                    "last_error_code": "internal",
                    "last_error_message": "seeded earlier transient",
                    "next_attempt_unix_ms": start + 250,
                }),
            )
            .await
            .unwrap();

        // While the fault stays on, the other event must complete and the
        // dead-letter write pace must stay bounded (no notification storm).
        let writes_before = faults::DL.load(SeqCst);
        tokio::time::sleep(Duration::from_millis(3250)).await;
        let writes = faults::DL.load(SeqCst) - writes_before;
        assert!(
            writes < 100,
            "backfill storm: {writes} dead-letter attempts in 3.25s"
        );
        assert_eq!(
            faults::CALLS.load(SeqCst),
            3,
            "the unrelated due event was starved by the backfill loop"
        );
        let scopes = store
            .show_config_entry()
            .await
            .unwrap()
            .mcp_servers["svc"]
            .scopes();
        assert!(
            !scopes.agents.contains_key("agent-1"),
            "the unrelated due removal never ran while the fault was on"
        );
        assert!(scopes.store.is_some());
        let queue = store
            .kv()
            .get_all_entities_async("service_events")
            .await
            .unwrap();
        assert_eq!(queue.len(), 1, "only the rejected event stays queued");
        let (key, stamped) = queue.into_iter().next().unwrap();
        assert_eq!(stamped["outcome"], "rejected");
        assert_eq!(stamped["attempts"], 1);

        // After the fault heals, the rejection backfills and settles.
        faults::MODE.store(0, SeqCst);
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let pending = store
                .kv()
                .get_all_entities_async("service_events")
                .await
                .unwrap();
            if pending.is_empty() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "queue never drained: {pending:?}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let failures = store
            .kv()
            .get_all_entities_async("service_event_failures")
            .await
            .unwrap();
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[&key]["error_message"], stamped["error_message"]);
        assert_eq!(failures[&key]["outcome"], "rejected");
        let scopes = store
            .show_config_entry()
            .await
            .unwrap()
            .mcp_servers["svc"]
            .scopes();
        assert_eq!(
            serde_json::to_value(&scopes.store).unwrap()["config"]["args"][0],
            "--rebound-rr4",
            "the dead-letter fault deleted the re-established binding"
        );
        std::fs::remove_file(path).ok();
    }

    // ---- RR-03 round 5 (dashi 四轮复审 修法要求) ----
    //
    // Premise/generation helpers shared by the round-5 regressions: the
    // claim premise is built by the production builder (real shape), the
    // generation readers go straight to the authoritative KV entities.

    async fn premise_for(store: &MCPStore, op: &str, value: &Value) -> Value {
        let filter = crate::service::panel_feed::premise_filter(op, value).unwrap();
        store.binding_premise(filter).await.unwrap()
    }

    async fn store_scope_generation(store: &MCPStore, service: &str) -> u64 {
        let entity = store
            .kv()
            .get_entity("service_definitions", service)
            .await
            .unwrap()
            .unwrap_or_else(|| panic!("no definition entity for {service}"));
        let definition: crate::kv::models::ServiceDefinitionEntity =
            serde_json::from_value(entity).unwrap();
        definition
            .scopes
            .store
            .as_ref()
            .unwrap_or_else(|| panic!("no store scope declared for {service}"))
            .generation
    }

    async fn counter_generation(store: &MCPStore, service: &str) -> Option<u64> {
        let tag = crate::service::panel_feed::scope_tag(&store_scope());
        store
            .kv()
            .get_entity("binding_generations", &format!("{service}:{tag}"))
            .await
            .unwrap()
            .map(|value| value["generation"].as_u64().unwrap())
    }

    async fn wait_queue_drained(store: &MCPStore, secs: u64) {
        let deadline = Instant::now() + Duration::from_secs(secs);
        loop {
            let pending = store
                .kv()
                .get_all_entities_async("service_events")
                .await
                .unwrap();
            if pending.is_empty() {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "queue never drained: {pending:?}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// RR-03 · round 5 (§二 跨租期执行权): a generation fences the unbind at
    /// execution time. Deleting and rebuilding the binding restarts its
    /// descriptor revision but not its generation, so a stale holder whose
    /// premise names the pre-delete generation is refused — the rebuilt
    /// binding survives.
    #[tokio::test]
    async fn stale_generation_premise_refuses_the_rebuilt_binding() {
        use crate::kv::entity::event_faults as faults;

        let _shared_store = super::shared_store_test_guard().lock().await;
        faults::reset();
        let path = temp_config_path();
        let namespace = format!("rr4-{}", uuid::Uuid::new_v4());
        let store = MCPStore::setup_with_options(StoreOptions {
            config_path: Some(path.clone()),
            store: Some(JsonStoreConfig::shared_memory()),
            namespace: Some(namespace),
            panel: PanelRole::ControlPanel,
            ..StoreOptions::default()
        })
        .unwrap();
        store
            .add_service(
                "svc",
                native_config(ScopeDeclarations {
                    store: Some(ScopeDescriptor::default()),
                    agents: HashMap::new(),
                }),
            )
            .await
            .unwrap();
        let first = store_scope_generation(&store, "svc").await;

        // Delete and rebuild the SAME binding with the SAME content: the
        // descriptor revision restarts, the generation must not.
        store
            .remove_service_scope("svc", &store_scope())
            .await
            .unwrap();
        wait_queue_drained(&store, 8).await;
        store
            .declare_service_scope("svc", &store_scope(), descriptor(json!({})))
            .await
            .unwrap();
        wait_queue_drained(&store, 8).await;
        let rebuilt = store_scope_generation(&store, "svc").await;
        assert!(
            rebuilt > first,
            "generation reused across delete/rebuild: {first} -> {rebuilt}"
        );
        assert_eq!(
            counter_generation(&store, "svc").await,
            Some(rebuilt),
            "counter and descriptor generation drifted apart"
        );

        // A stale holder whose premise still names the pre-delete generation
        // is refused by the execution fence, without deleting anything.
        let stale = json!([{
            "service": "svc",
            "definition": 1,
            "scopes": [{"scope": "store", "generation": first, "revision": 1}],
        }]);
        let scope = store_scope();
        let error = store
            .kernel
            .control
            .commit_remove_service_scope(&store, "svc", &scope, Some(&stale))
            .await
            .unwrap_err();
        assert_eq!(error.code(), crate::error::FailureCode::ConfigConflict);
        assert!(
            error
                .message()
                .contains("changed since the unbind was queued"),
            "fence message: {}",
            error.message()
        );
        assert!(
            store
                .show_config_entry()
                .await
                .unwrap()
                .mcp_servers["svc"]
                .scopes()
                .store
                .is_some(),
            "the stale generation fence deleted the rebuilt binding"
        );
        std::fs::remove_file(path).ok();
    }

    /// RR-03 · round 6 (P1-β): bindings born outside the declare path are
    /// never committed with the schema-default generation 0. The add funnel
    /// (`register_configured_definition`, shared by public add, import,
    /// seed and reset-rebuild) re-issues identity from the shared counter,
    /// so a stale queued unbind whose premise names generation 0 cannot
    /// match — let alone tear down — the rebuilt binding it predates.
    #[tokio::test]
    async fn rebuilt_bindings_carry_server_assigned_identity_against_zero_premises() {
        let _shared_store = super::shared_store_test_guard().lock().await;
        let path = temp_config_path();
        let namespace = format!("rr4-{}", uuid::Uuid::new_v4());
        let store = MCPStore::setup_with_options(StoreOptions {
            config_path: Some(path.clone()),
            store: Some(JsonStoreConfig::shared_memory()),
            namespace: Some(namespace),
            panel: PanelRole::ControlPanel,
            ..StoreOptions::default()
        })
        .unwrap();
        store
            .add_service(
                "svc",
                native_config(ScopeDeclarations {
                    store: Some(ScopeDescriptor::default()),
                    agents: HashMap::new(),
                }),
            )
            .await
            .unwrap();
        wait_queue_drained(&store, 8).await;
        let first = store_scope_generation(&store, "svc").await;
        assert!(
            first >= 1,
            "a fresh add committed the schema-default generation 0"
        );
        assert_eq!(
            counter_generation(&store, "svc").await,
            Some(first),
            "counter and descriptor generation drifted apart on add"
        );

        // Rebuild through the public paths (full remove + add — the
        // reset-recovery sequence from the round-5 fault log), then attack
        // it with a stale unbind whose premise still names the pre-identity
        // generation 0.
        store.remove_service("svc").await.unwrap();
        wait_queue_drained(&store, 8).await;
        store
            .add_service(
                "svc",
                native_config(ScopeDeclarations {
                    store: Some(ScopeDescriptor::default()),
                    agents: HashMap::new(),
                }),
            )
            .await
            .unwrap();
        wait_queue_drained(&store, 8).await;
        let rebuilt = store_scope_generation(&store, "svc").await;
        assert!(
            rebuilt > first,
            "generation reused across remove/add rebuild: {first} -> {rebuilt}"
        );

        let stale_zero = json!([{
            "service": "svc",
            "definition": 1,
            "scopes": [{"scope": "store", "generation": 0, "revision": 1}],
        }]);
        let scope = store_scope();
        let error = store
            .kernel
            .control
            .commit_remove_service_scope(&store, "svc", &scope, Some(&stale_zero))
            .await
            .unwrap_err();
        assert_eq!(error.code(), crate::error::FailureCode::ConfigConflict);
        assert!(
            error
                .message()
                .contains("changed since the unbind was queued"),
            "zero-premise fence message: {}",
            error.message()
        );
        assert!(
            store
                .show_config_entry()
                .await
                .unwrap()
                .mcp_servers["svc"]
                .scopes()
                .store
                .is_some(),
            "the zero-premise unbind deleted the rebuilt binding"
        );
        std::fs::remove_file(path).ok();
    }

    /// RR-03 · round 6 (P1-β): a counter entity that exists but does not
    /// carry an explicit generation >= 1 is corruption — allocation must
    /// refuse loudly instead of silently re-issuing generation 1, which
    /// could collide with an identity some earlier binding already used.
    #[tokio::test]
    async fn a_damaged_generation_counter_refuses_allocation() {
        let _shared_store = super::shared_store_test_guard().lock().await;
        let path = temp_config_path();
        let namespace = format!("rr4-{}", uuid::Uuid::new_v4());
        let store = MCPStore::setup_with_options(StoreOptions {
            config_path: Some(path.clone()),
            store: Some(JsonStoreConfig::shared_memory()),
            namespace: Some(namespace),
            panel: PanelRole::ControlPanel,
            ..StoreOptions::default()
        })
        .unwrap();
        store
            .add_service(
                "svc",
                native_config(ScopeDeclarations {
                    store: Some(ScopeDescriptor::default()),
                    agents: HashMap::new(),
                }),
            )
            .await
            .unwrap();
        wait_queue_drained(&store, 8).await;
        let healthy = store_scope_generation(&store, "svc").await;
        assert!(healthy >= 1);

        let tag = format!("svc:{}", crate::service::panel_feed::scope_tag(&store_scope()));
        for (damaged, message) in [
            (
                json!({}),
                "does not carry an explicit u64 generation",
            ),
            (
                json!({ "generation": 0 }),
                "holds generation 0",
            ),
            (
                json!({ "generation": u64::MAX }),
                "is exhausted",
            ),
        ] {
            store
                .kv()
                .put_entity("binding_generations", &tag, damaged)
                .await
                .unwrap();
            let error = store
                .declare_service_scope("svc", &store_scope(), descriptor(json!({})))
                .await
                .unwrap_err();
            assert_eq!(error.code(), crate::error::FailureCode::Internal);
            assert!(
                error.message().contains(message),
                "damaged counter {message:?}: {}",
                error.message()
            );
            // The binding must be untouched by the refused allocation.
            assert_eq!(
                store_scope_generation(&store, "svc").await,
                healthy,
                "a refused allocation still rewrote the binding"
            );
        }
        std::fs::remove_file(path).ok();
    }

    /// RR-03 · round 6 (P1-α): a successor that rebuilds the binding between
    /// a holder's definition commit and its post-commit half survives every
    /// stale write. The generation fence dispossesses the holder — no file
    /// rewrite, no projection, no instance teardown — the successor's world
    /// stands, and the event closes normally.
    #[tokio::test]
    async fn a_dispossessed_unbind_holder_never_touches_the_successors_rebuild() {
        use crate::kv::entity::event_faults as faults;
        use std::sync::atomic::Ordering::SeqCst;

        let _shared_store = super::shared_store_test_guard().lock().await;
        faults::reset();
        let path = temp_config_path();
        let namespace = format!("rr4-{}", uuid::Uuid::new_v4());
        let store = MCPStore::setup_with_options(StoreOptions {
            config_path: Some(path.clone()),
            store: Some(JsonStoreConfig::shared_memory()),
            namespace: Some(namespace),
            panel: PanelRole::ControlPanel,
            ..StoreOptions::default()
        })
        .unwrap();
        store
            .add_service(
                "svc",
                native_config(ScopeDeclarations {
                    store: Some(ScopeDescriptor::default()),
                    agents: HashMap::new(),
                }),
            )
            .await
            .unwrap();
        // A declare seeds the counter so the premise and the fence compare
        // explicit generations.
        store
            .declare_service_scope("svc", &store_scope(), descriptor(json!({})))
            .await
            .unwrap();
        wait_queue_drained(&store, 8).await;
        let holder_generation = store_scope_generation(&store, "svc").await;
        let premise = json!([{
            "service": "svc",
            "definition": 1,
            "scopes": [{"scope": "store", "generation": holder_generation, "revision": 1}],
        }]);

        // Park the holder right after its definition commit.
        faults::HOLD_UNBIND.store(1, SeqCst);
        let holder_store = std::sync::Arc::clone(&store);
        let holder_scope = store_scope();
        let holder = tokio::spawn(async move {
            let generation = holder_store
                .kernel
                .control
                .commit_remove_service_scope(&holder_store, "svc", &holder_scope, Some(&premise))
                .await?;
            holder_store
                .kernel
                .control
                .sync_removed_service_scope(&holder_store, "svc", &holder_scope, generation)
                .await
        });
        let deadline = Instant::now() + Duration::from_secs(8);
        while faults::UNBIND_PARKED.load(SeqCst) == 0 {
            assert!(
                Instant::now() < deadline,
                "the holder never reached its post-commit park"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // The definition commit landed: the scope is gone from the KV
        // definition while the holder waits.
        let entity = store
            .kv()
            .get_entity("service_definitions", "svc")
            .await
            .unwrap()
            .unwrap();
        let committed: crate::kv::models::ServiceDefinitionEntity =
            serde_json::from_value(entity).unwrap();
        assert!(
            committed.scopes.store.is_none(),
            "the holder parked before its definition commit"
        );

        // The successor rebuilds the binding inside the window.
        store
            .declare_service_scope(
                "svc",
                &store_scope(),
                descriptor(json!({"args": ["--successor"]})),
            )
            .await
            .unwrap();
        wait_queue_drained(&store, 8).await;
        let successor_generation = store_scope_generation(&store, "svc").await;
        assert!(
            successor_generation > holder_generation,
            "the successor reused the deleted generation"
        );

        // Release the holder: it must return without writing anything.
        faults::HOLD_UNBIND.store(0, SeqCst);
        holder.await.unwrap().unwrap();

        // The successor's binding survives in the KV view, the file, and the
        // counter.
        let scopes = store
            .show_config_entry()
            .await
            .unwrap()
            .mcp_servers["svc"]
            .scopes();
        assert!(
            scopes.store.is_some()
                && serde_json::to_value(&scopes.store).unwrap()["config"]["args"][0]
                    == "--successor",
            "the dispossessed holder destroyed the successor's rebuild"
        );
        let file_text = std::fs::read_to_string(&path).unwrap();
        assert!(
            file_text.contains("--successor"),
            "the dispossessed holder rewrote the stale config over the file: {file_text}"
        );
        assert_eq!(
            counter_generation(&store, "svc").await,
            Some(successor_generation),
            "the dispossessed holder disturbed the generation counter"
        );
        let successor_instance =
            ServiceInstanceKey::new("svc".to_string(), store_scope()).instance_id();
        assert!(
            store
                .kernel
                .control
                .registry
                .find_instance(successor_instance)
                .await
                .is_some(),
            "the dispossessed holder tore down the successor's live instance"
        );
        faults::reset();
        std::fs::remove_file(path).ok();
    }

    /// RR-03 · round 6 (P1-α): the fenced file save is scoped to the binding
    /// this commit deleted. An unrelated service added to the file inside the
    /// takeover window survives the save; the stale whole-config write it
    /// replaces would have erased it.
    #[tokio::test]
    async fn a_fenced_unbind_save_keeps_a_concurrent_service_added_to_the_file() {
        use crate::kv::entity::event_faults as faults;
        use std::sync::atomic::Ordering::SeqCst;

        let _shared_store = super::shared_store_test_guard().lock().await;
        faults::reset();
        let path = temp_config_path();
        let namespace = format!("rr4-{}", uuid::Uuid::new_v4());
        let store = MCPStore::setup_with_options(StoreOptions {
            config_path: Some(path.clone()),
            store: Some(JsonStoreConfig::shared_memory()),
            namespace: Some(namespace),
            panel: PanelRole::ControlPanel,
            ..StoreOptions::default()
        })
        .unwrap();
        store
            .add_service(
                "svc",
                native_config(ScopeDeclarations {
                    store: Some(ScopeDescriptor::default()),
                    agents: HashMap::new(),
                }),
            )
            .await
            .unwrap();
        store
            .declare_service_scope("svc", &store_scope(), descriptor(json!({})))
            .await
            .unwrap();
        wait_queue_drained(&store, 8).await;
        let holder_generation = store_scope_generation(&store, "svc").await;
        let premise = json!([{
            "service": "svc",
            "definition": 1,
            "scopes": [{"scope": "store", "generation": holder_generation, "revision": 1}],
        }]);

        faults::HOLD_UNBIND.store(1, SeqCst);
        let holder_store = std::sync::Arc::clone(&store);
        let holder_scope = store_scope();
        let holder = tokio::spawn(async move {
            let generation = holder_store
                .kernel
                .control
                .commit_remove_service_scope(&holder_store, "svc", &holder_scope, Some(&premise))
                .await?;
            holder_store
                .kernel
                .control
                .sync_removed_service_scope(&holder_store, "svc", &holder_scope, generation)
                .await
        });
        let deadline = Instant::now() + Duration::from_secs(8);
        while faults::UNBIND_PARKED.load(SeqCst) == 0 {
            assert!(
                Instant::now() < deadline,
                "the holder never reached its post-commit park"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        // An unrelated service joins the file inside the window.
        store
            .add_service(
                "svc2",
                native_config(ScopeDeclarations {
                    store: Some(descriptor(json!({"args": ["--svc2-file"]}))),
                    agents: HashMap::new(),
                }),
            )
            .await
            .unwrap();
        wait_queue_drained(&store, 8).await;
        let file_text = std::fs::read_to_string(&path).unwrap();
        assert!(
            file_text.contains("--svc2-file"),
            "svc2 never reached the file: {file_text}"
        );

        faults::HOLD_UNBIND.store(0, SeqCst);
        holder.await.unwrap().unwrap();

        // The unbind committed: svc's store binding is gone from the file,
        // and svc2's entry survived the scoped save untouched.
        let file: Value = serde_json::from_str(
            &std::fs::read_to_string(&path).unwrap(),
        )
        .unwrap();
        assert!(
            file["mcpServers"]["svc"]["_mcpstore"]["scopes"]["store"].is_null(),
            "the unbind did not clean svc's store scope from the file: {file}"
        );
        assert_eq!(
            file["mcpServers"]["svc2"]["_mcpstore"]["scopes"]["store"]["config"]["args"][0],
            "--svc2-file",
            "the fenced save clobbered the concurrent service: {file}"
        );
        faults::reset();
        std::fs::remove_file(path).ok();
    }

    /// RR-03 · round 6 (P1-α): the conditional definition projection reports
    /// a lost revision race instead of writing, and skips the in-memory
    /// registry refresh — the concurrent writer's newer definition stands.
    #[tokio::test]
    async fn a_lost_definition_projection_cas_reports_loss_and_writes_nothing() {
        let _shared_store = super::shared_store_test_guard().lock().await;
        let path = temp_config_path();
        let namespace = format!("rr4-{}", uuid::Uuid::new_v4());
        let store = MCPStore::setup_with_options(StoreOptions {
            config_path: Some(path.clone()),
            store: Some(JsonStoreConfig::shared_memory()),
            namespace: Some(namespace),
            panel: PanelRole::ControlPanel,
            ..StoreOptions::default()
        })
        .unwrap();
        store
            .add_service(
                "svc",
                native_config(ScopeDeclarations {
                    store: Some(ScopeDescriptor::default()),
                    agents: HashMap::new(),
                }),
            )
            .await
            .unwrap();
        wait_queue_drained(&store, 8).await;
        let (_, revision) = store
            .kv()
            .get_entity_with_revision("service_definitions", "svc")
            .await
            .unwrap()
            .unwrap();
        let stale_view = store.definition_server_config("svc").await.unwrap().unwrap();

        // A concurrent writer rewrites the definition behind the helper's
        // back.
        store
            .declare_service_scope(
                "svc",
                &store_scope(),
                descriptor(json!({"args": ["--later"]})),
            )
            .await
            .unwrap();
        wait_queue_drained(&store, 8).await;

        let landed = store
            .sync_definition_projection_if_unchanged(
                "svc",
                &stale_view,
                chrono::Utc::now().timestamp(),
                &revision,
            )
            .await
            .unwrap();
        assert!(!landed, "a stale-revision projection reported success");

        // The newer definition stands in KV, and the in-memory registry was
        // not rewound to the stale view.
        let scopes = store
            .show_config_entry()
            .await
            .unwrap()
            .mcp_servers["svc"]
            .scopes();
        assert!(
            scopes.store.is_some()
                && serde_json::to_value(&scopes.store).unwrap()["config"]["args"][0] == "--later",
            "the lost projection clobbered the newer definition"
        );
        let registry_view = store
            .kernel
            .control
            .registry
            .find_definition("svc")
            .await
            .unwrap();
        let registry_args = registry_view
            .scopes
            .store
            .as_ref()
            .map(|descriptor| {
                descriptor.config.get("args").and_then(Value::as_array).map(|args| args[0].clone())
            })
            .flatten();
        assert_eq!(
            registry_args,
            Some(json!("--later")),
            "the lost projection rewound the in-memory registry"
        );
        std::fs::remove_file(path).ok();
    }

    /// RR-03 · round 5 (§三.1): generations are never reused — an identical
    /// re-declare, a content change, a reset-driven rebuild and a store
    /// restart each continue the counter.
    #[tokio::test]
    async fn binding_generations_survive_reset_and_never_restart() {
        let _shared_store = super::shared_store_test_guard().lock().await;
        let path = temp_config_path();
        let namespace = format!("rr5-{}", uuid::Uuid::new_v4());
        let options = || StoreOptions {
            config_path: Some(path.clone()),
            store: Some(JsonStoreConfig::shared_memory()),
            namespace: Some(namespace.clone()),
            panel: PanelRole::ControlPanel,
            ..StoreOptions::default()
        };
        let store = MCPStore::setup_with_options(options()).unwrap();
        store
            .add_service(
                "svc",
                native_config(ScopeDeclarations {
                    store: Some(ScopeDescriptor::default()),
                    agents: HashMap::new(),
                }),
            )
            .await
            .unwrap();
        let first = store_scope_generation(&store, "svc").await;
        store
            .declare_service_scope("svc", &store_scope(), descriptor(json!({})))
            .await
            .unwrap();
        wait_queue_drained(&store, 8).await;
        let after_same = store_scope_generation(&store, "svc").await;
        assert!(after_same > first, "identical re-declare reused generation");
        store
            .declare_service_scope(
                "svc",
                &store_scope(),
                descriptor(json!({"args": ["--changed"]})),
            )
            .await
            .unwrap();
        wait_queue_drained(&store, 8).await;
        let after_changed = store_scope_generation(&store, "svc").await;
        assert!(after_changed > after_same);

        // Reset deletes user state; counters and the queue are execution
        // metadata and must survive it.
        store.reset_config().await.unwrap();
        assert!(
            counter_generation(&store, "svc").await.is_some(),
            "reset deleted the binding generation counter"
        );
        store
            .add_service(
                "svc",
                native_config(ScopeDeclarations {
                    store: Some(ScopeDescriptor::default()),
                    agents: HashMap::new(),
                }),
            )
            .await
            .unwrap();
        store
            .declare_service_scope("svc", &store_scope(), descriptor(json!({})))
            .await
            .unwrap();
        wait_queue_drained(&store, 8).await;
        let after_reset = store_scope_generation(&store, "svc").await;
        assert!(
            after_reset > after_changed,
            "generation restarted after reset: {after_reset}"
        );

        // A restart — a fresh instance on the same store — continues the
        // counter too.
        let restarted = MCPStore::setup_with_options(options()).unwrap();
        restarted
            .declare_service_scope(
                "svc",
                &store_scope(),
                descriptor(json!({"args": ["--after-restart"]})),
            )
            .await
            .unwrap();
        wait_queue_drained(&restarted, 8).await;
        let after_restart = store_scope_generation(&restarted, "svc").await;
        assert!(after_restart > after_reset, "restart reused a generation");
        std::fs::remove_file(path).ok();
    }

    /// RR-03 · round 5 (§三 recovery premise): a claim abandoned by a dead
    /// holder recovers through the lease expiry — the op runs exactly once
    /// against the unchanged bindings it locked.
    #[tokio::test]
    async fn interrupted_claim_recovers_when_the_world_is_unchanged() {
        use crate::kv::entity::event_faults as faults;
        use std::sync::atomic::Ordering::SeqCst;

        let _shared_store = super::shared_store_test_guard().lock().await;
        faults::reset();
        let path = temp_config_path();
        let namespace = format!("rr4-{}", uuid::Uuid::new_v4());
        let store = MCPStore::setup_with_options(StoreOptions {
            config_path: Some(path.clone()),
            store: Some(JsonStoreConfig::shared_memory()),
            namespace: Some(namespace),
            panel: PanelRole::ControlPanel,
            ..StoreOptions::default()
        })
        .unwrap();
        store
            .add_service(
                "svc",
                native_config(ScopeDeclarations {
                    store: Some(ScopeDescriptor::default()),
                    agents: HashMap::new(),
                }),
            )
            .await
            .unwrap();

        let request = json!({
            "op": "remove_scope",
            "service_name": "svc",
            "scope": serde_json::to_value(store_scope()).unwrap(),
        });
        let premise = premise_for(&store, "remove_scope", &request).await;
        let start = chrono::Utc::now().timestamp_millis();
        store
            .kv()
            .put_entity(
                "service_events",
                "interrupted",
                json!({
                    "op": "remove_scope",
                    "service_name": "svc",
                    "scope": serde_json::to_value(store_scope()).unwrap(),
                    "enqueued_unix_ms": start,
                    "claim_unix_ms": start - 10_000,
                    "claim_premise": premise,
                }),
            )
            .await
            .unwrap();
        wait_queue_drained(&store, 8).await;
        assert_eq!(
            faults::CALLS.load(SeqCst),
            1,
            "the interrupted unbind never recovered through the expired lease"
        );
        assert!(
            store
                .find_instance(instance_id("svc", store_scope()))
                .await
                .is_none()
        );
        let failures = store
            .kv()
            .get_all_entities_async("service_event_failures")
            .await
            .unwrap();
        assert!(failures.is_empty(), "a clean recovery dead-lettered: {failures:?}");
        std::fs::remove_file(path).ok();
    }

    /// RR-03 · round 5 (§三 双写失败恢复): an abandoned claim whose bindings
    /// moved on (rebind while the holder was gone) closes stale with an
    /// honest "could not be confirmed" — it never re-executes against the
    /// rebound binding and never infers a rejection it cannot prove.
    #[tokio::test]
    async fn interrupted_claim_closes_stale_after_a_rebind() {
        use crate::kv::entity::event_faults as faults;
        use std::sync::atomic::Ordering::SeqCst;

        let _shared_store = super::shared_store_test_guard().lock().await;
        faults::reset();
        let path = temp_config_path();
        let namespace = format!("rr4-{}", uuid::Uuid::new_v4());
        let store = MCPStore::setup_with_options(StoreOptions {
            config_path: Some(path.clone()),
            store: Some(JsonStoreConfig::shared_memory()),
            namespace: Some(namespace),
            panel: PanelRole::ControlPanel,
            ..StoreOptions::default()
        })
        .unwrap();
        store
            .add_service(
                "svc",
                native_config(ScopeDeclarations {
                    store: Some(ScopeDescriptor::default()),
                    agents: HashMap::new(),
                }),
            )
            .await
            .unwrap();

        let request = json!({
            "op": "remove_scope",
            "service_name": "svc",
            "scope": serde_json::to_value(store_scope()).unwrap(),
        });
        let stale_premise = premise_for(&store, "remove_scope", &request).await;
        // The world moves on while the holder is gone; only THEN does the
        // abandoned claim surface to recovery.
        store
            .declare_service_scope(
                "svc",
                &store_scope(),
                descriptor(json!({"args": ["--rebound-stale"]})),
            )
            .await
            .unwrap();
        wait_queue_drained(&store, 8).await;
        let start = chrono::Utc::now().timestamp_millis();
        store
            .kv()
            .put_entity(
                "service_events",
                "abandoned",
                json!({
                    "op": "remove_scope",
                    "service_name": "svc",
                    "scope": serde_json::to_value(store_scope()).unwrap(),
                    "enqueued_unix_ms": start,
                    "claim_unix_ms": start - 10_000,
                    "claim_premise": stale_premise,
                }),
            )
            .await
            .unwrap();
        wait_queue_drained(&store, 8).await;
        assert_eq!(
            faults::CALLS.load(SeqCst),
            0,
            "recovery replayed the abandoned unbind against the rebound binding"
        );
        let scopes = store
            .show_config_entry()
            .await
            .unwrap()
            .mcp_servers["svc"]
            .scopes();
        assert!(
            scopes.store.is_some()
                && serde_json::to_value(&scopes.store).unwrap()["config"]["args"][0]
                    == "--rebound-stale",
            "the stale recovery lost the rebound binding"
        );
        let failures = store
            .kv()
            .get_all_entities_async("service_event_failures")
            .await
            .unwrap();
        assert_eq!(failures.len(), 1);
        assert_eq!(failures["abandoned"]["outcome"], "stale");
        let message = failures["abandoned"]["error_message"].as_str().unwrap();
        assert!(
            message.contains("could not be confirmed"),
            "stale close must not claim an outcome it cannot prove: {message}"
        );
        assert!(
            !message.contains("not applied"),
            "stale close must never infer 'not applied': {message}"
        );
        std::fs::remove_file(path).ok();
    }

    /// RR-03 · round 5 (补充1 退避期换绑): a request sitting out a transient
    /// backoff keeps its ORIGINAL claim premise; a binding re-established
    /// during the window is protected by the generation fence, and the old
    /// request stays findable as a closed rejection.
    #[tokio::test]
    async fn backoff_window_rebind_never_becomes_the_unbind_target() {
        use crate::kv::entity::event_faults as faults;
        use std::sync::atomic::Ordering::SeqCst;

        let _shared_store = super::shared_store_test_guard().lock().await;
        faults::reset();
        let path = temp_config_path();
        let namespace = format!("rr4-{}", uuid::Uuid::new_v4());
        let store = MCPStore::setup_with_options(StoreOptions {
            config_path: Some(path.clone()),
            store: Some(JsonStoreConfig::shared_memory()),
            namespace: Some(namespace),
            panel: PanelRole::ControlPanel,
            ..StoreOptions::default()
        })
        .unwrap();
        store
            .add_service(
                "svc",
                native_config(ScopeDeclarations {
                    store: Some(ScopeDescriptor::default()),
                    agents: HashMap::new(),
                }),
            )
            .await
            .unwrap();

        let request = json!({
            "op": "remove_scope",
            "service_name": "svc",
            "scope": serde_json::to_value(store_scope()).unwrap(),
        });
        let premise = premise_for(&store, "remove_scope", &request).await;
        // One transient failure happened; the retry waits out its backoff
        // holding the premise observed at that failure.
        let start = chrono::Utc::now().timestamp_millis();
        store
            .kv()
            .put_entity(
                "service_events",
                "backoff-rebind",
                json!({
                    "op": "remove_scope",
                    "service_name": "svc",
                    "scope": serde_json::to_value(store_scope()).unwrap(),
                    "enqueued_unix_ms": start,
                    "attempts": 1,
                    "last_error_code": "internal",
                    "last_error_message": "seeded earlier transient",
                    "next_attempt_unix_ms": start + 400,
                    "claim_premise": premise,
                }),
            )
            .await
            .unwrap();
        // The rebind lands inside the backoff window.
        store
            .declare_service_scope(
                "svc",
                &store_scope(),
                descriptor(json!({"args": ["--rebound-backoff"]})),
            )
            .await
            .unwrap();
        wait_queue_drained(&store, 8).await;
        tokio::time::sleep(Duration::from_millis(600)).await;
        wait_queue_drained(&store, 8).await;

        // The fence itself is the one apply_remove invocation (CALLS == 1):
        // it refused the request instead of deleting anything — proven by
        // the surviving rebound binding and the refusal record below.
        assert_eq!(
            faults::CALLS.load(SeqCst),
            1,
            "the backoff retry ran more than the single fenced invocation"
        );
        let scopes = store
            .show_config_entry()
            .await
            .unwrap()
            .mcp_servers["svc"]
            .scopes();
        assert!(
            scopes.store.is_some()
                && serde_json::to_value(&scopes.store).unwrap()["config"]["args"][0]
                    == "--rebound-backoff",
            "the backoff retry deleted the rebound binding"
        );
        let failures = store
            .kv()
            .get_all_entities_async("service_event_failures")
            .await
            .unwrap();
        assert_eq!(failures.len(), 1);
        assert_eq!(failures["backoff-rebind"]["outcome"], "rejected");
        assert!(
            failures["backoff-rebind"]["error_message"]
                .as_str()
                .unwrap()
                .contains("changed since the unbind was queued"),
            "the old request must stay findable with its real refusal: {:?}",
            failures["backoff-rebind"]
        );
        std::fs::remove_file(path).ok();
    }

    /// RR-03 · round 6 (γ, real transient): a committed unbind whose file
    /// flush fails carries its committed-pending stamp through the backoff;
    /// a rebind landing inside the window is protected by the generation
    /// fence when the resumed sync fires — and the resume itself never
    /// re-runs the business half.
    #[tokio::test]
    async fn a_committed_unbinds_resume_yields_to_a_rebound_binding() {
        use crate::kv::entity::event_faults as faults;
        use std::sync::atomic::Ordering::SeqCst;

        let _shared_store = super::shared_store_test_guard().lock().await;
        faults::reset();
        let path = temp_config_path();
        let namespace = format!("rr4-{}", uuid::Uuid::new_v4());
        let store = MCPStore::setup_with_options(StoreOptions {
            config_path: Some(path.clone()),
            store: Some(JsonStoreConfig::shared_memory()),
            namespace: Some(namespace),
            panel: PanelRole::ControlPanel,
            ..StoreOptions::default()
        })
        .unwrap();
        store
            .add_service(
                "svc",
                native_config(ScopeDeclarations {
                    store: Some(ScopeDescriptor::default()),
                    agents: HashMap::new(),
                }),
            )
            .await
            .unwrap();
        // A declare seeds the definition entity's scope projection (and the
        // generation counter) so the unbind below commits against it.
        store
            .declare_service_scope("svc", &store_scope(), descriptor(json!({})))
            .await
            .unwrap();
        wait_queue_drained(&store, 8).await;

        // Block the file flush: the unbind's KV commit succeeds but its
        // config-file save fails — a real transient failure recorded with
        // backoff bookkeeping. The initiator parks in its own wait; the
        // test drives the window from here.
        let mut permissions = std::fs::metadata(&path).unwrap().permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&path, permissions).unwrap();
        let parked = Arc::clone(&store);
        let remover = tokio::spawn(async move {
            parked
                .remove_service_scope("svc", &store_scope())
                .await
                .ok()
        });

        // The rebind lands inside the unbind's backoff window.
        tokio::time::sleep(Duration::from_millis(250)).await;
        std::fs::set_permissions(
            &path,
            {
                let mut permissions = std::fs::metadata(&path).unwrap().permissions();
                permissions.set_readonly(false);
                permissions
            },
        )
        .unwrap();
        store
            .declare_service_scope(
                "svc",
                &store_scope(),
                descriptor(json!({"args": ["--rebound-real"]})),
            )
            .await
            .unwrap();
        let _ = remover.await;

        // The retry fires after the backoff: the committed-pending stamp
        // routes it to the OWED SYNC (the business half must not re-run),
        // and the generation fence makes the resume yield to the rebound
        // binding — nothing of the successor's world is touched, the event
        // closes applied, and no rejection is invented.
        wait_queue_drained(&store, 15).await;
        let failures = store
            .kv()
            .get_all_entities_async("service_event_failures")
            .await
            .unwrap();
        assert!(
            failures.is_empty(),
            "the resume must not invent a rejection: {failures:?}"
        );
        assert_eq!(
            faults::CALLS.load(SeqCst),
            1,
            "the retry must not re-run the business unbind"
        );
        let scopes = store
            .show_config_entry()
            .await
            .unwrap()
            .mcp_servers["svc"]
            .scopes();
        assert!(
            scopes.store.is_some()
                && serde_json::to_value(&scopes.store).unwrap()["config"]["args"][0]
                    == "--rebound-real",
            "the backoff retry deleted the rebound binding"
        );
        std::fs::remove_file(path).ok();
    }

    /// RR-03 · round 6 (γ headline): a committed unbind whose file flush
    /// keeps failing must NOT close as a deterministic rejection — the
    /// committed-pending stamp routes the retry to the owed file/instance
    /// sync (the business half runs exactly once), and once the file is
    /// writable again the resume lands the sync: the stale binding leaves
    /// the file, so the next seed cannot resurrect it into the KV truth.
    #[tokio::test]
    async fn a_committed_unbind_resumes_its_owed_sync_instead_of_rerunning() {
        use crate::kv::entity::event_faults as faults;
        use std::sync::atomic::Ordering::SeqCst;

        let _shared_store = super::shared_store_test_guard().lock().await;
        faults::reset();
        let path = temp_config_path();
        let namespace = format!("rr4-{}", uuid::Uuid::new_v4());
        let store = MCPStore::setup_with_options(StoreOptions {
            config_path: Some(path.clone()),
            store: Some(JsonStoreConfig::shared_memory()),
            namespace: Some(namespace),
            panel: PanelRole::ControlPanel,
            ..StoreOptions::default()
        })
        .unwrap();
        store
            .add_service(
                "svc",
                native_config(ScopeDeclarations {
                    store: Some(ScopeDescriptor::default()),
                    agents: HashMap::new(),
                }),
            )
            .await
            .unwrap();
        store
            .declare_service_scope("svc", &store_scope(), descriptor(json!({})))
            .await
            .unwrap();
        wait_queue_drained(&store, 8).await;
        let binding_generation = store_scope_generation(&store, "svc").await;

        // Freeze the flush target: the definition commit lands, the stamp
        // lands, the file save fails.
        let mut permissions = std::fs::metadata(&path).unwrap().permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&path, permissions).unwrap();
        let parked = Arc::clone(&store);
        let remover = tokio::spawn(async move {
            parked
                .remove_service_scope("svc", &store_scope())
                .await
                .ok()
        });

        // The commit + stamp + first sync failure: the event stays queued
        // with the stamp and backoff bookkeeping, the KV truth lost the
        // binding, the file (frozen) still holds it, and the business half
        // ran exactly once.
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let events = store
                .kv()
                .get_all_entities_async("service_events")
                .await
                .unwrap();
            let stamped = events.values().find(|value| {
                value["op"] == "remove_scope" && value["committed_sync"].is_object()
            });
            if let Some(value) = stamped {
                assert_eq!(
                    value["committed_sync"]["deleted_generation"],
                    binding_generation,
                    "the stamp must name the generation this commit deleted"
                );
                assert!(
                    value["attempts"].as_u64().unwrap_or(0) >= 1,
                    "the sync failure must carry backoff bookkeeping: {value}"
                );
                break;
            }
            assert!(
                Instant::now() < deadline,
                "the committed-pending stamp never landed within 8s: {events:?}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let kv_view = store
            .show_config_entry()
            .await
            .unwrap()
            .mcp_servers
            .get("svc")
            .map(|server| server.scopes().store.is_none())
            .unwrap_or(true);
        assert!(kv_view, "the definition commit must be visible in KV");
        let file_text = std::fs::read_to_string(&path).unwrap();
        assert!(
            file_text.contains("\"store\""),
            "the frozen file must still hold the stale binding"
        );
        assert_eq!(
            faults::CALLS.load(SeqCst),
            1,
            "the business unbind must run exactly once"
        );

        // Heal the file: the resumed sync removes the stale binding.
        let mut permissions = std::fs::metadata(&path).unwrap().permissions();
        permissions.set_readonly(false);
        std::fs::set_permissions(&path, permissions).unwrap();
        let _ = remover.await;
        wait_queue_drained(&store, 15).await;

        let file_text = std::fs::read_to_string(&path).unwrap();
        assert!(
            !file_text.contains("\"store\""),
            "the resumed sync must remove the stale binding from the file: {file_text}"
        );
        let failures = store
            .kv()
            .get_all_entities_async("service_event_failures")
            .await
            .unwrap();
        assert!(
            failures.is_empty(),
            "the resume must not close as a rejection: {failures:?}"
        );
        assert_eq!(
            faults::CALLS.load(SeqCst),
            1,
            "the resume must not re-run the business unbind"
        );
        std::fs::remove_file(path).ok();
    }

    /// RR-03 · round 6 (γ crash coverage): a holder that dies between its
    /// committed-pending stamp and its sync leaves an expired claim whose
    /// premise no longer matches (the commit changed the world itself).
    /// Recovery must resume the owed sync — not close the event stale with
    /// the stale file binding still able to resurrect.
    #[tokio::test]
    async fn a_committed_pending_unbind_survives_its_holder_death() {
        use crate::kv::entity::event_faults as faults;
        use std::sync::atomic::Ordering::SeqCst;

        let _shared_store = super::shared_store_test_guard().lock().await;
        faults::reset();
        let path = temp_config_path();
        let namespace = format!("rr4-{}", uuid::Uuid::new_v4());
        let store = MCPStore::setup_with_options(StoreOptions {
            config_path: Some(path.clone()),
            store: Some(JsonStoreConfig::shared_memory()),
            namespace: Some(namespace),
            panel: PanelRole::ControlPanel,
            ..StoreOptions::default()
        })
        .unwrap();
        store
            .add_service(
                "svc",
                native_config(ScopeDeclarations {
                    store: Some(ScopeDescriptor::default()),
                    agents: HashMap::new(),
                }),
            )
            .await
            .unwrap();
        store
            .declare_service_scope("svc", &store_scope(), descriptor(json!({})))
            .await
            .unwrap();
        wait_queue_drained(&store, 8).await;
        let binding_generation = store_scope_generation(&store, "svc").await;

        // Park the feed's consumer right after the commit (inside the sync
        // half), with the file frozen so the sync cannot complete.
        let mut permissions = std::fs::metadata(&path).unwrap().permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&path, permissions).unwrap();
        faults::HOLD_UNBIND.store(1, SeqCst);
        let parked = Arc::clone(&store);
        let remover = tokio::spawn(async move {
            parked
                .remove_service_scope("svc", &store_scope())
                .await
                .ok()
        });
        let deadline = Instant::now() + Duration::from_secs(8);
        while faults::UNBIND_PARKED.load(SeqCst) == 0 {
            assert!(
                Instant::now() < deadline,
                "the consumer never reached its post-commit park"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let events = store
            .kv()
            .get_all_entities_async("service_events")
            .await
            .unwrap();
        let value = events.values().next().unwrap();
        assert!(
            value["committed_sync"].is_object(),
            "the stamp must land before the post-commit half: {value}"
        );
        assert_eq!(
            value["committed_sync"]["deleted_generation"],
            binding_generation,
            "the stamp must name the generation this commit deleted"
        );
        assert_eq!(
            faults::CALLS.load(SeqCst),
            1,
            "the business unbind must run exactly once"
        );

        // Release the park: the sync fails (file frozen) and the transient
        // bookkeeping lands with the CURRENT revision (the stamp bumped it).
        faults::HOLD_UNBIND.store(0, SeqCst);
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let events = store
                .kv()
                .get_all_entities_async("service_events")
                .await
                .unwrap();
            let pending = events.values().find(|value| value["op"] == "remove_scope");
            if let Some(value) = pending {
                if value.get("claim_unix_ms").is_none()
                    && value["attempts"].as_u64().unwrap_or(0) >= 1
                    && value["committed_sync"].is_object()
                {
                    break;
                }
            }
            assert!(
                Instant::now() < deadline,
                "the failed sync never reached its bookkeeping: {events:?}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        // A holder that dies before its bookkeeping leaves an expired claim
        // instead. Hand-forge exactly that state on the queued entity.
        let (mut forged, revision) = store
            .kv()
            .get_entity_with_revision("service_events", events.keys().next().unwrap())
            .await
            .unwrap()
            .unwrap();
        if let Some(object) = forged.as_object_mut() {
            object.insert(
                "claim_unix_ms".to_string(),
                serde_json::json!(chrono::Utc::now().timestamp_millis() - 30_000),
            );
        }
        store
            .kv()
            .compare_and_put_entity_revision(
                "service_events",
                events.keys().next().unwrap(),
                &revision,
                forged,
            )
            .await
            .unwrap()
            .unwrap_or_else(|| panic!("the forged expired claim lost its CAS"));

        // Heal the file: the next scan must resume the owed sync, not close
        // the event stale.
        let mut permissions = std::fs::metadata(&path).unwrap().permissions();
        permissions.set_readonly(false);
        std::fs::set_permissions(&path, permissions).unwrap();
        let _ = remover.await;
        wait_queue_drained(&store, 15).await;

        let file_text = std::fs::read_to_string(&path).unwrap();
        assert!(
            !file_text.contains("\"store\""),
            "the resumed sync must remove the stale binding from the file: {file_text}"
        );
        let failures = store
            .kv()
            .get_all_entities_async("service_event_failures")
            .await
            .unwrap();
        assert!(
            failures.is_empty(),
            "the resume must not close stale with the sync still owed: {failures:?}"
        );
        assert_eq!(
            faults::CALLS.load(SeqCst),
            1,
            "the resume must not re-run the business unbind"
        );
        std::fs::remove_file(path).ok();
    }

    /// RR-03 · round 5 (§三.3 无关服务指纹): the premise covers only what the
    /// op reads and writes — an unrelated service added while the unbind
    /// waits out its backoff must not invalidate it.
    #[tokio::test]
    async fn unrelated_service_changes_do_not_invalidate_a_pending_unbind() {
        use crate::kv::entity::event_faults as faults;
        use std::sync::atomic::Ordering::SeqCst;

        let _shared_store = super::shared_store_test_guard().lock().await;
        faults::reset();
        let path = temp_config_path();
        let namespace = format!("rr4-{}", uuid::Uuid::new_v4());
        let store = MCPStore::setup_with_options(StoreOptions {
            config_path: Some(path.clone()),
            store: Some(JsonStoreConfig::shared_memory()),
            namespace: Some(namespace),
            panel: PanelRole::ControlPanel,
            ..StoreOptions::default()
        })
        .unwrap();
        store
            .add_service(
                "svc",
                native_config(ScopeDeclarations {
                    store: Some(ScopeDescriptor::default()),
                    agents: HashMap::new(),
                }),
            )
            .await
            .unwrap();

        let request = json!({
            "op": "remove_scope",
            "service_name": "svc",
            "scope": serde_json::to_value(store_scope()).unwrap(),
        });
        let premise = premise_for(&store, "remove_scope", &request).await;
        let start = chrono::Utc::now().timestamp_millis();
        store
            .kv()
            .put_entity(
                "service_events",
                "unrelated",
                json!({
                    "op": "remove_scope",
                    "service_name": "svc",
                    "scope": serde_json::to_value(store_scope()).unwrap(),
                    "enqueued_unix_ms": start,
                    // Expired claim from the failed attempt: the retry's
                    // premise equality check runs against the scoped
                    // fingerprint.
                    "claim_unix_ms": start - 10_000,
                    "claim_premise": premise,
                    "attempts": 1,
                    "last_error_code": "internal",
                    "last_error_message": "seeded earlier transient",
                    "next_attempt_unix_ms": start + 250,
                }),
            )
            .await
            .unwrap();
        // Unrelated service lands inside the window.
        store
            .add_service(
                "other",
                native_config(ScopeDeclarations {
                    store: Some(ScopeDescriptor::default()),
                    agents: HashMap::new(),
                }),
            )
            .await
            .unwrap();
        wait_queue_drained(&store, 8).await;
        assert_eq!(
            faults::CALLS.load(SeqCst),
            1,
            "the legal unbind was invalidated by an unrelated service"
        );
        let config = store.show_config_entry().await.unwrap();
        assert!(
            config.mcp_servers["svc"].scopes().store.is_none(),
            "the unbind never executed"
        );
        assert!(
            config.mcp_servers.contains_key("other"),
            "the unrelated service was disturbed"
        );
        std::fs::remove_file(path).ok();
    }

    /// RR-03 · round 5 (补充2 重置丢重试): reset deletes user state but must
    /// leave queued events and generation counters alone — the pending
    /// unbind stays queued through the reset and closes with an honest
    /// deterministic outcome afterwards, and a rebuilt binding continues
    /// the generation sequence.
    #[tokio::test]
    async fn reset_keeps_queued_events_and_generations() {
        use crate::kv::entity::event_faults as faults;
        use std::sync::atomic::Ordering::SeqCst;

        let _shared_store = super::shared_store_test_guard().lock().await;
        faults::reset();
        let path = temp_config_path();
        let namespace = format!("rr4-{}", uuid::Uuid::new_v4());
        let store = MCPStore::setup_with_options(StoreOptions {
            config_path: Some(path.clone()),
            store: Some(JsonStoreConfig::shared_memory()),
            namespace: Some(namespace),
            panel: PanelRole::ControlPanel,
            ..StoreOptions::default()
        })
        .unwrap();
        store
            .add_service(
                "svc",
                native_config(ScopeDeclarations {
                    store: Some(ScopeDescriptor::default()),
                    agents: HashMap::new(),
                }),
            )
            .await
            .unwrap();
        // A declare seeds the generation counter before the pending unbind
        // exists, so the survival assertion below is meaningful.
        store
            .declare_service_scope("svc", &store_scope(), descriptor(json!({})))
            .await
            .unwrap();
        wait_queue_drained(&store, 8).await;
        let generation = store_scope_generation(&store, "svc").await;

        let request = json!({
            "op": "remove_scope",
            "service_name": "svc",
            "scope": serde_json::to_value(store_scope()).unwrap(),
        });
        let premise = premise_for(&store, "remove_scope", &request).await;
        // Due well after the reset completes, so the reset wins the race
        // deterministically.
        let start = chrono::Utc::now().timestamp_millis();
        store
            .kv()
            .put_entity(
                "service_events",
                "pending-reset",
                json!({
                    "op": "remove_scope",
                    "service_name": "svc",
                    "scope": serde_json::to_value(store_scope()).unwrap(),
                    "enqueued_unix_ms": start,
                    "attempts": 1,
                    "last_error_code": "internal",
                    "last_error_message": "seeded earlier transient",
                    "next_attempt_unix_ms": start + 1500,
                    "claim_premise": premise,
                }),
            )
            .await
            .unwrap();
        store.reset_config().await.unwrap();
        // The queued unbind survived the reset.
        let queue = store
            .kv()
            .get_all_entities_async("service_events")
            .await
            .unwrap();
        assert!(
            queue.contains_key("pending-reset"),
            "reset deleted the queued event: {queue:?}"
        );
        assert!(
            counter_generation(&store, "svc").await.is_some(),
            "reset deleted the binding generation counter"
        );
        // After the reset the unbind closes deterministically: the
        // definition it targeted no longer exists. The single fenced
        // invocation (CALLS == 1) is the refusal, not a deletion.
        wait_queue_drained(&store, 10).await;
        assert_eq!(
            faults::CALLS.load(SeqCst),
            1,
            "the unbind ran more than the single fenced invocation"
        );
        let failures = store
            .kv()
            .get_all_entities_async("service_event_failures")
            .await
            .unwrap();
        assert_eq!(failures.len(), 1);
        assert_eq!(failures["pending-reset"]["outcome"], "rejected");

        // A rebuilt binding continues the generation sequence.
        store
            .add_service(
                "svc",
                native_config(ScopeDeclarations {
                    store: Some(ScopeDescriptor::default()),
                    agents: HashMap::new(),
                }),
            )
            .await
            .unwrap();
        store
            .declare_service_scope("svc", &store_scope(), descriptor(json!({})))
            .await
            .unwrap();
        wait_queue_drained(&store, 8).await;
        assert!(
            store_scope_generation(&store, "svc").await > generation,
            "generation restarted after reset"
        );
        std::fs::remove_file(path).ok();
    }

    /// RR-03 · round 5 (§四 计时器): a steady stream of legal notifications
    /// must not starve the rescan — the decided event's backfill keeps its
    /// bounded pace during the storm and settles once the fault heals.
    #[tokio::test]
    async fn notification_storm_cannot_starve_the_backoff_rescan() {
        use crate::kv::entity::event_faults as faults;
        use std::sync::atomic::Ordering::SeqCst;

        let _shared_store = super::shared_store_test_guard().lock().await;
        faults::reset();
        let path = temp_config_path();
        let namespace = format!("rr4-{}", uuid::Uuid::new_v4());
        let store = MCPStore::setup_with_options(StoreOptions {
            config_path: Some(path.clone()),
            store: Some(JsonStoreConfig::shared_memory()),
            namespace: Some(namespace),
            panel: PanelRole::ControlPanel,
            ..StoreOptions::default()
        })
        .unwrap();
        store
            .add_service(
                "svc",
                native_config(ScopeDeclarations {
                    store: Some(ScopeDescriptor::default()),
                    agents: HashMap::from([("agent-1".to_string(), ScopeDescriptor::default())]),
                }),
            )
            .await
            .unwrap();

        // A decided rejection whose dead-letter write keeps failing.
        faults::MODE.store(faults::FAIL_DL, SeqCst);
        let start = chrono::Utc::now().timestamp_millis();
        store
            .kv()
            .put_entity(
                "service_events",
                "stuck",
                json!({
                    "op": "remove_scope",
                    "service_name": "svc",
                    "scope": serde_json::to_value(agent_scope("agent-1")).unwrap(),
                    "enqueued_unix_ms": start,
                    "outcome": "rejected",
                    "error_code": "config_conflict",
                    "error_message": "scope store of svc is not declared",
                    "attempts": 1,
                    "finished_unix_ms": start,
                }),
            )
            .await
            .unwrap();

        // Notification storm: legal declare/remove churn, one pair after
        // another, keeping the feed busy for a fixed 4s window — the rescan
        // interval should fire several times inside it.
        let storm_end = Instant::now() + Duration::from_secs(4);
        while Instant::now() < storm_end {
            store
                .declare_service_scope(
                    "svc",
                    &agent_scope("agent-1"),
                    descriptor(json!({"args": ["--storm"]})),
                )
                .await
                .unwrap();
            store
                .remove_service_scope("svc", &agent_scope("agent-1"))
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        // The interval rescan fired through the storm: the stuck event's
        // backfill made progress instead of waiting for a quiet second.
        let stuck = store
            .kv()
            .get_entity("service_events", "stuck")
            .await
            .unwrap()
            .expect("the stuck event vanished");
        let writes = stuck["outcome_write_attempts"].as_u64().unwrap_or(0);
        assert!(
            writes >= 2,
            "the rescan was starved by the notification storm: {writes} backfill attempts"
        );
        assert_eq!(stuck["outcome"], "rejected", "the rejection was overwritten");
        let queue = store
            .kv()
            .get_all_entities_async("service_events")
            .await
            .unwrap();
        assert_eq!(
            queue.len(),
            1,
            "the storm's own events never settled: {queue:?}"
        );
        let scopes = store
            .show_config_entry()
            .await
            .unwrap()
            .mcp_servers["svc"]
            .scopes();
        assert!(
            !scopes.agents.contains_key("agent-1"),
            "the storm's removal never ran"
        );

        // After the fault heals, the rejection backfills and settles.
        faults::MODE.store(0, SeqCst);
        wait_queue_drained(&store, 8).await;
        let failures = store
            .kv()
            .get_all_entities_async("service_event_failures")
            .await
            .unwrap();
        assert_eq!(failures.len(), 1);
        assert_eq!(failures["stuck"]["outcome"], "rejected");
        std::fs::remove_file(path).ok();
    }

    /// RR-03 · T03 (dashi 阻断二): an event already stamped applied answers
    /// the waiting initiator and is cleaned up WITHOUT the op re-executing —
    /// a replay of a remove_scope would tear down the declared binding.
    #[tokio::test]
    async fn applied_tombstone_is_cleaned_up_and_never_replayed() {
        let path = temp_config_path();
        let scopes = ScopeDeclarations {
            store: Some(ScopeDescriptor::default()),
            agents: HashMap::new(),
        };
        let store = MCPStore::setup_with_options(store_options(Some(path.clone()))).unwrap();
        store
            .add_service("svc", native_config(scopes))
            .await
            .unwrap();

        // An event whose outcome is already decided (success tombstone) for
        // an operation that would succeed if replayed — removing the declared
        // Store scope. The consumer must skip the apply and clean it up.
        store
            .put_service_event(serde_json::json!({
                "op": "remove_scope",
                "service_name": "svc",
                "scope": serde_json::to_value(store_scope()).unwrap(),
                "outcome": "applied",
            }))
            .await
            .unwrap();

        // The event left the queue and the binding survives the replay.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let pending = store
                .kv()
                .get_all_entities_async("service_events")
                .await
                .unwrap();
            if pending.is_empty() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "tombstoned event never cleaned up: {pending:?}"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(
            store
                .kernel
                .control
                .registry
                .find_definition("svc")
                .await
                .unwrap()
                .scopes
                .store
                .is_some(),
            "the tombstoned remove_scope replayed and deleted the declared Store scope"
        );
        let failures = store
            .kv()
            .get_all_entities_async("service_event_failures")
            .await
            .unwrap();
        assert!(failures.is_empty(), "no rejection was recorded: {failures:?}");

        std::fs::remove_file(path).ok();
    }

    /// RR-03 · T03: a transient apply failure backs off with bounded retries
    /// and recovers once the environment heals — the event is not abandoned
    /// and not rejected.
    #[tokio::test]
    async fn transient_apply_failure_backs_off_then_recovers_within_budget() {
        let path = temp_config_path();
        let scopes = ScopeDeclarations {
            store: Some(ScopeDescriptor::default()),
            agents: HashMap::new(),
        };
        let store = MCPStore::setup_with_options(store_options(Some(path.clone()))).unwrap();
        store
            .add_service("svc", native_config(scopes))
            .await
            .unwrap();

        // Freeze the flush target: the KV truth updates but the file flush
        // fails, so the event stays pending with retry bookkeeping.
        let mut permissions = std::fs::metadata(&path).unwrap().permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&path, permissions).unwrap();
        let mut patched = native_config(ScopeDeclarations {
            store: Some(ScopeDescriptor::default()),
            agents: HashMap::new(),
        });
        patched.command = Some("fixture-command-patched".to_string());
        // Scope edits go through scope APIs; update_service only takes the base config.
        patched.mcpstore = None;
        let producer_error = store.update_service("svc", patched).await.unwrap_err();
        assert!(
            producer_error.message().contains("not consumed"),
            "expected an honest wait timeout, got: {producer_error}"
        );

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut seen_attempts = 0u64;
        while Instant::now() < deadline {
            let events = store
                .kv()
                .get_all_entities_async("service_events")
                .await
                .unwrap();
            if let Some((_, value)) = events.iter().next() {
                seen_attempts = seen_attempts.max(value["attempts"].as_u64().unwrap_or(0));
                if seen_attempts >= 1 {
                    assert!(value["next_attempt_unix_ms"].is_u64());
                }
            }
            if seen_attempts >= 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            seen_attempts >= 1,
            "no retry bookkeeping on the pending event within 5s"
        );

        // Heal the environment: a later retry applies and the event clears.
        let mut permissions = std::fs::metadata(&path).unwrap().permissions();
        permissions.set_readonly(false);
        std::fs::set_permissions(&path, permissions).unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let pending = store
                .kv()
                .get_all_entities_async("service_events")
                .await
                .unwrap();
            if pending.is_empty() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "event never recovered after the environment healed; last: {pending:?}"
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        assert!(store
            .kernel
            .control
            .registry
            .find_definition("svc")
            .await
            .unwrap()
            .base_config["command"]
            == "fixture-command-patched");
        let failures = store
            .kv()
            .get_all_entities_async("service_event_failures")
            .await
            .unwrap();
        assert!(failures.is_empty(), "recovery must not dead-letter: {failures:?}");

        std::fs::remove_file(path).ok();
    }

    /// RR-03 · T03: when the transient failure persists, retries stop at the
    /// budget and leave a queryable exhausted record — never a silent drop and
    /// never an infinite replay.
    #[tokio::test]
    async fn transient_apply_failure_exhausts_its_budget_into_a_queryable_record() {
        let path = temp_config_path();
        let scopes = ScopeDeclarations {
            store: Some(ScopeDescriptor::default()),
            agents: HashMap::new(),
        };
        let store = MCPStore::setup_with_options(store_options(Some(path.clone()))).unwrap();
        store
            .add_service("svc", native_config(scopes))
            .await
            .unwrap();

        let mut permissions = std::fs::metadata(&path).unwrap().permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&path, permissions).unwrap();
        let mut patched = native_config(ScopeDeclarations {
            store: Some(ScopeDescriptor::default()),
            agents: HashMap::new(),
        });
        patched.command = Some("fixture-command-patched".to_string());
        // Scope edits go through scope APIs; update_service only takes the base config.
        patched.mcpstore = None;
        let producer_error = store.update_service("svc", patched.clone()).await.unwrap_err();
        assert!(
            producer_error.message().contains("not consumed"),
            "expected an honest wait timeout, got: {producer_error}"
        );

        // Five attempts at 1/2/4/8s backoff, then a queryable exhausted record.
        let deadline = Instant::now() + Duration::from_secs(30);
        let record = loop {
            let failures = store
                .kv()
                .get_all_entities_async("service_event_failures")
                .await
                .unwrap();
            if let Some(record) = failures.values().next().cloned() {
                break record;
            }
            assert!(
                Instant::now() < deadline,
                "no exhausted record within 30s — retries are unbounded or silently dropped"
            );
            tokio::time::sleep(Duration::from_millis(250)).await;
        };
        assert_eq!(record["outcome"], "exhausted");
        assert_eq!(record["attempts"], 5);
        assert!(
            record["error_message"].as_str().unwrap().contains("IO error"),
            "exhausted record lost the last failure: {record}"
        );
        let pending = store
            .kv()
            .get_all_entities_async("service_events")
            .await
            .unwrap();
        assert!(
            pending.is_empty(),
            "exhausted event left in the replay queue: {pending:?}"
        );
        // KV truth carried the update; only the file flush failed.
        assert!(store
            .kernel
            .control
            .registry
            .find_definition("svc")
            .await
            .unwrap()
            .base_config["command"]
            == "fixture-command-patched");

        std::fs::set_permissions(&path, {
            let mut permissions = std::fs::metadata(&path).unwrap().permissions();
            permissions.set_readonly(false);
            permissions
        })
        .unwrap();
        std::fs::remove_file(path).ok();
    }

    #[tokio::test]
    async fn removing_scope_only_removes_its_exact_instance() {
        let _shared_store = super::shared_store_test_guard().lock().await;
        let path = temp_config_path();
        let scopes = ScopeDeclarations {
            store: Some(ScopeDescriptor::default()),
            agents: HashMap::from([
                ("agent-1".to_string(), ScopeDescriptor::default()),
                ("agent-2".to_string(), ScopeDescriptor::default()),
            ]),
        };
        let store = MCPStore::setup_with_options(store_options(Some(path.clone()))).unwrap();
        store
            .add_service("svc", native_config(scopes))
            .await
            .unwrap();

        let store_id = instance_id("svc", store_scope());
        let agent_1_scope = agent_scope("agent-1");
        let agent_1_id = instance_id("svc", agent_1_scope.clone());
        let agent_2_id = instance_id("svc", agent_scope("agent-2"));
        install_tool(&store, store_id, tool("store-tool")).await;
        install_tool(&store, agent_1_id, tool("agent-1-tool")).await;
        install_tool(&store, agent_2_id, tool("agent-2-tool")).await;
        store
            .upsert_instance_tools_projection(store_id, &[tool("store-tool")])
            .await
            .unwrap();
        store
            .upsert_instance_tools_projection(agent_1_id, &[tool("agent-1-tool")])
            .await
            .unwrap();
        store
            .upsert_instance_tools_projection(agent_2_id, &[tool("agent-2-tool")])
            .await
            .unwrap();

        let agent_1_session = store
            .create_session(CreateSessionRequest::agent("agent-1-session", "agent-1"))
            .await
            .unwrap();
        store
            .bind_service_to_session(&agent_1_session.session_key, agent_1_id)
            .await
            .unwrap();
        store
            .set_session_tool_visibility(
                &agent_1_session.session_key,
                vec![SessionToolSelection {
                    instance_id: agent_1_id,
                    tool_name: "agent-1-tool".to_string(),
                }],
            )
            .await
            .unwrap();
        store
            .set_context_tool_visibility(agent_1_id, vec!["agent-1-tool".to_string()])
            .await
            .unwrap();
        store
            .set_tool_preference(agent_1_id, "agent-1-tool", "return_direct", json!(true))
            .await
            .unwrap();
        store
            .set_tool_route(
                agent_1_id,
                "agent-1-tool",
                ToolRoutePatch::default().with_display_name("agent-1-renamed"),
            )
            .await
            .unwrap();

        let agent_2_session = store
            .create_session(CreateSessionRequest::agent("agent-2-session", "agent-2"))
            .await
            .unwrap();
        store
            .bind_service_to_session(&agent_2_session.session_key, agent_2_id)
            .await
            .unwrap();
        store
            .set_session_tool_visibility(
                &agent_2_session.session_key,
                vec![SessionToolSelection {
                    instance_id: agent_2_id,
                    tool_name: "agent-2-tool".to_string(),
                }],
            )
            .await
            .unwrap();
        store
            .set_context_tool_visibility(agent_2_id, vec!["agent-2-tool".to_string()])
            .await
            .unwrap();
        store
            .set_tool_preference(agent_2_id, "agent-2-tool", "return_direct", json!(true))
            .await
            .unwrap();
        store
            .set_tool_route(
                agent_2_id,
                "agent-2-tool",
                ToolRoutePatch::default().with_display_name("agent-2-renamed"),
            )
            .await
            .unwrap();

        store
            .remove_service_scope("svc", &agent_1_scope)
            .await
            .unwrap();

        assert!(store.find_instance(agent_1_id).await.is_none());
        assert!(store.find_instance(store_id).await.is_some());
        assert!(store.find_instance(agent_2_id).await.is_some());
        assert!(store
            .kv()
            .get_entity("service_instances", &agent_1_id.to_string())
            .await
            .unwrap()
            .is_none());
        assert!(store
            .kv()
            .get_entity("tools", &format!("{agent_1_id}:agent-1-tool"))
            .await
            .unwrap()
            .is_none());
        assert!(store
            .kv()
            .get_entity("tools", &format!("{store_id}:store-tool"))
            .await
            .unwrap()
            .is_some());
        assert!(store
            .kv()
            .get_entity("tools", &format!("{agent_2_id}:agent-2-tool"))
            .await
            .unwrap()
            .is_some());
        assert!(store
            .list_session_services(&agent_1_session.session_key)
            .await
            .unwrap()
            .is_empty());
        assert!(store
            .list_session_tools(&agent_1_session.session_key)
            .await
            .unwrap()
            .is_empty());
        assert_eq!(
            store
                .list_session_services(&agent_2_session.session_key)
                .await
                .unwrap()[0]
                .instance_id,
            agent_2_id
        );
        assert_eq!(
            store
                .list_session_tools(&agent_2_session.session_key)
                .await
                .unwrap()[0]
                .instance_id,
            agent_2_id
        );
        for (state_type, state_key) in [
            (
                "context_tool_visibility",
                format!("agent:agent-1:{agent_1_id}"),
            ),
            (
                "tool_preferences",
                format!("agent:agent-1:{agent_1_id}:agent-1-tool"),
            ),
            ("tool_routes", format!("{agent_1_id}:agent-1-tool")),
        ] {
            assert!(store
                .kv()
                .get_state(state_type, &state_key)
                .await
                .unwrap()
                .is_none());
        }
        for (state_type, state_key) in [
            (
                "context_tool_visibility",
                format!("agent:agent-2:{agent_2_id}"),
            ),
            (
                "tool_preferences",
                format!("agent:agent-2:{agent_2_id}:agent-2-tool"),
            ),
            ("tool_routes", format!("{agent_2_id}:agent-2-tool")),
        ] {
            assert!(store
                .kv()
                .get_state(state_type, &state_key)
                .await
                .unwrap()
                .is_some());
        }

        let definition = store
            .kernel
            .control
            .registry
            .find_definition("svc")
            .await
            .unwrap();
        assert!(definition.scopes.store.is_some());
        assert!(!definition.scopes.agents.contains_key("agent-1"));
        assert!(definition.scopes.agents.contains_key("agent-2"));
        let config = store.kernel.control.config_manager.load_or_empty().unwrap();
        let config_scopes = config.mcp_servers["svc"].scopes();
        assert!(config_scopes.store.is_some());
        assert!(!config_scopes.agents.contains_key("agent-1"));
        assert!(config_scopes.agents.contains_key("agent-2"));
        let stored_definition: ServiceDefinitionEntity = serde_json::from_value(
            store
                .kv()
                .get_entity("service_definitions", "svc")
                .await
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(stored_definition.scopes, definition.scopes);

        let db = MCPStore::setup_with_options(StoreOptions {
            config_path: None,
            store: Some(JsonStoreConfig::shared_memory()),
            namespace: Some(format!("scope-remove-db-{}", uuid::Uuid::new_v4())),
            diagnostics: None,
            panel: PanelRole::ControlPanel,
        })
        .unwrap();
        copy_cache_snapshot(&store, &db).await;
        db.load_from_db().await.unwrap();
        let db_definition = db
            .kernel
            .control
            .registry
            .find_definition("svc")
            .await
            .unwrap();
        assert!(db_definition.scopes.store.is_some());
        assert!(!db_definition.scopes.agents.contains_key("agent-1"));
        assert!(db_definition.scopes.agents.contains_key("agent-2"));
        assert!(db.find_instance(agent_1_id).await.is_none());
        assert!(db.find_instance(store_id).await.is_some());
        assert!(db.find_instance(agent_2_id).await.is_some());

        let restored_id = store
            .declare_service_scope("svc", &agent_1_scope, ScopeDescriptor::default())
            .await
            .unwrap();
        assert_eq!(restored_id, agent_1_id);
        assert!(store
            .list_session_services(&agent_1_session.session_key)
            .await
            .unwrap()
            .is_empty());
        assert!(store
            .list_session_tools(&agent_1_session.session_key)
            .await
            .unwrap()
            .is_empty());
        assert!(store
            .kv()
            .get_state(
                "context_tool_visibility",
                &format!("agent:agent-1:{agent_1_id}"),
            )
            .await
            .unwrap()
            .is_none());
        assert!(store
            .kv()
            .get_state(
                "tool_preferences",
                &format!("agent:agent-1:{agent_1_id}:agent-1-tool"),
            )
            .await
            .unwrap()
            .is_none());
        assert!(store
            .kv()
            .get_state("tool_routes", &format!("{agent_1_id}:agent-1-tool"))
            .await
            .unwrap()
            .is_none());

        std::fs::remove_file(path).ok();
    }

    #[tokio::test]
    async fn reset_scope_updates_all_definition_projections() {
        let _shared_store = super::shared_store_test_guard().lock().await;
        let path = temp_config_path();
        let scopes = ScopeDeclarations {
            store: Some(ScopeDescriptor::default()),
            agents: HashMap::from([
                ("agent-1".to_string(), ScopeDescriptor::default()),
                ("agent-2".to_string(), ScopeDescriptor::default()),
            ]),
        };
        let store = MCPStore::setup_with_options(store_options(Some(path.clone()))).unwrap();
        store
            .add_service("alpha", native_config(scopes.clone()))
            .await
            .unwrap();
        store
            .add_service("beta", native_config(scopes))
            .await
            .unwrap();

        let agent_1_scope = agent_scope("agent-1");
        store.reset_scope(&agent_1_scope).await.unwrap();

        let saved = store.kernel.control.config_manager.load_or_empty().unwrap();
        for service_name in ["alpha", "beta"] {
            let config_scopes = saved.mcp_servers[service_name].scopes();
            assert!(config_scopes.store.is_some());
            assert!(!config_scopes.agents.contains_key("agent-1"));
            assert!(config_scopes.agents.contains_key("agent-2"));

            let definition = store
                .kernel
                .control
                .registry
                .find_definition(service_name)
                .await
                .unwrap();
            assert_eq!(definition.scopes, config_scopes);
            let cached: ServiceDefinitionEntity = serde_json::from_value(
                store
                    .kv()
                    .get_entity("service_definitions", service_name)
                    .await
                    .unwrap()
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(cached.scopes, config_scopes);

            assert!(store
                .find_instance(instance_id(service_name, agent_1_scope.clone()))
                .await
                .is_none());
            assert!(store
                .find_instance(instance_id(service_name, store_scope()))
                .await
                .is_some());
            assert!(store
                .find_instance(instance_id(service_name, agent_scope("agent-2")))
                .await
                .is_some());
        }

        let db = MCPStore::setup_with_options(StoreOptions {
            config_path: None,
            store: Some(JsonStoreConfig::shared_memory()),
            namespace: Some(format!("scope-reset-db-{}", uuid::Uuid::new_v4())),
            diagnostics: None,
            panel: PanelRole::ControlPanel,
        })
        .unwrap();
        copy_cache_snapshot(&store, &db).await;
        db.load_from_db().await.unwrap();
        assert!(db
            .list_scope_instances(&agent_1_scope)
            .await
            .unwrap()
            .is_empty());
        assert_eq!(
            db.list_scope_instances(&store_scope()).await.unwrap().len(),
            2
        );
        assert_eq!(
            db.list_scope_instances(&agent_scope("agent-2"))
                .await
                .unwrap()
                .len(),
            2
        );
        for service_name in ["alpha", "beta"] {
            let definition = db
                .kernel
                .control
                .registry
                .find_definition(service_name)
                .await
                .unwrap();
            assert!(definition.scopes.store.is_some());
            assert!(!definition.scopes.agents.contains_key("agent-1"));
            assert!(definition.scopes.agents.contains_key("agent-2"));
        }

        std::fs::remove_file(path).ok();
    }

    #[tokio::test]
    async fn db_source_scope_writes_use_definition_projection() {
        let config_path = temp_config_path();
        let store = MCPStore::setup_with_options(StoreOptions {
            config_path: Some(config_path.clone()),
            store: Some(JsonStoreConfig::memory()),
            namespace: Some(format!("scope-write-db-{}", uuid::Uuid::new_v4())),
            diagnostics: None,
            panel: PanelRole::ControlPanel,
        })
        .unwrap();
        store
            .add_service("alpha", native_config(ScopeDeclarations::store_only()))
            .await
            .unwrap();
        store
            .add_service("beta", native_config(ScopeDeclarations::store_only()))
            .await
            .unwrap();
        wait_for_definition(&store, "alpha").await;
        wait_for_definition(&store, "beta").await;
        assert!(std::path::Path::new(&config_path).exists());

        let scope = agent_scope("agent-1");
        let alpha_id = store
            .declare_service_scope(
                "alpha",
                &scope,
                descriptor(json!({"env": {"AGENT": "one"}})),
            )
            .await
            .unwrap();
        let beta_id = store
            .declare_service_scope("beta", &scope, ScopeDescriptor::default())
            .await
            .unwrap();
        wait_for_instance(&store, alpha_id, true).await;
        wait_for_instance(&store, beta_id, true).await;

        store.remove_service_scope("alpha", &scope).await.unwrap();
        wait_for_instance(&store, alpha_id, false).await;
        assert!(store.find_instance(beta_id).await.is_some());

        store.reset_scope(&scope).await.unwrap();
        wait_for_instance(&store, beta_id, false).await;
        store.load_from_db().await.unwrap();
        for service_name in ["alpha", "beta"] {
            let definition = store
                .kernel
                .control
                .registry
                .find_definition(service_name)
                .await
                .unwrap();
            assert!(definition.scopes.store.is_some());
            assert!(!definition.scopes.agents.contains_key("agent-1"));
        }
        assert!(store.find_instance(alpha_id).await.is_none());
        assert!(store.find_instance(beta_id).await.is_none());
    }

    #[tokio::test]
    async fn tool_routes_are_isolated_by_instance_id() {
        let path = temp_config_path();
        let scopes = ScopeDeclarations {
            store: None,
            agents: HashMap::from([
                ("agent-1".to_string(), ScopeDescriptor::default()),
                ("agent-2".to_string(), ScopeDescriptor::default()),
            ]),
        };
        let store = MCPStore::setup_with_options(store_options(Some(path.clone()))).unwrap();
        store
            .add_service("svc", native_config(scopes))
            .await
            .unwrap();

        let agent_1_id = instance_id("svc", agent_scope("agent-1"));
        let agent_2_id = instance_id("svc", agent_scope("agent-2"));
        install_tool(&store, agent_1_id, tool("echo")).await;
        install_tool(&store, agent_2_id, tool("echo")).await;

        let rule = store
            .set_tool_route(
                agent_1_id,
                "echo",
                ToolRoutePatch::default()
                    .with_display_name("say")
                    .rename_argument("text", "message")
                    .hide_argument("debug", false),
            )
            .await
            .unwrap();
        assert_eq!(rule.instance_id, agent_1_id);
        assert_eq!(rule.scope, agent_scope("agent-1"));
        assert_eq!(rule.tool_name, "echo");

        assert!(store
            .get_tool_route(agent_1_id, "echo")
            .await
            .unwrap()
            .is_some());
        assert!(store
            .get_tool_route(agent_2_id, "echo")
            .await
            .unwrap()
            .is_none());
        assert!(store
            .kv()
            .get_state("tool_routes", &format!("{agent_1_id}:echo"))
            .await
            .unwrap()
            .is_some());
        assert!(store
            .kv()
            .get_state("tool_routes", &format!("{agent_2_id}:echo"))
            .await
            .unwrap()
            .is_none());

        let (_, resolved_name, transformed_args) = store
            .resolve_routed_tool_call(agent_1_id, "say", json!({"message": "hello"}))
            .await
            .unwrap();
        assert_eq!(resolved_name, "echo");
        assert_eq!(transformed_args, json!({"text": "hello", "debug": false}));
        let (_, resolved_name, untouched_args) = store
            .resolve_routed_tool_call(agent_2_id, "echo", json!({"text": "hello"}))
            .await
            .unwrap();
        assert_eq!(resolved_name, "echo");
        assert_eq!(untouched_args, json!({"text": "hello"}));

        std::fs::remove_file(path).ok();
    }

    #[tokio::test]
    async fn instance_owned_policy_apis_derive_scope_from_instance_id() {
        let path = temp_config_path();
        let scopes = ScopeDeclarations {
            store: Some(ScopeDescriptor::default()),
            agents: HashMap::from([("agent-1".to_string(), ScopeDescriptor::default())]),
        };
        let store = MCPStore::setup_with_options(store_options(Some(path.clone()))).unwrap();
        store
            .add_service("svc", native_config(scopes))
            .await
            .unwrap();

        let store_id = instance_id("svc", store_scope());
        let agent_id = instance_id("svc", agent_scope("agent-1"));
        install_tool(&store, store_id, tool("echo")).await;
        install_tool(&store, agent_id, tool("echo")).await;

        let store_visibility = store
            .set_context_tool_visibility(store_id, vec!["echo".to_string()])
            .await
            .unwrap();
        let agent_visibility = store
            .set_context_tool_visibility(agent_id, Vec::new())
            .await
            .unwrap();
        assert_eq!(store_visibility.context_key, "store");
        assert_eq!(store_visibility.scope, store_scope());
        assert_eq!(agent_visibility.context_key, "agent:agent-1");
        assert_eq!(agent_visibility.scope, agent_scope("agent-1"));
        assert_eq!(
            store
                .list_tool_entries_for_instance_with_filter(
                    store_id,
                    ToolVisibilityFilter::Available,
                )
                .await
                .unwrap()
                .len(),
            1
        );
        assert!(store
            .list_tool_entries_for_instance_with_filter(agent_id, ToolVisibilityFilter::Available,)
            .await
            .unwrap()
            .is_empty());

        store
            .set_tool_preference(store_id, "echo", "return_direct", json!(true))
            .await
            .unwrap();
        store
            .set_tool_preference(agent_id, "echo", "return_direct", json!(false))
            .await
            .unwrap();
        assert_eq!(
            store
                .get_tool_preference(store_id, "echo", "return_direct")
                .await
                .unwrap(),
            Some(json!(true))
        );
        assert_eq!(
            store
                .get_tool_preference(agent_id, "echo", "return_direct")
                .await
                .unwrap(),
            Some(json!(false))
        );

        std::fs::remove_file(path).ok();
    }

    #[tokio::test]
    async fn component_enable_disable_preserves_override_fields() {
        let path = temp_config_path();
        let store = MCPStore::setup_with_options(store_options(Some(path.clone()))).unwrap();
        store
            .add_service(
                "svc",
                native_config(ScopeDeclarations {
                    store: Some(ScopeDescriptor::default()),
                    agents: HashMap::new(),
                }),
            )
            .await
            .unwrap();
        let id = store_instance_id("svc");
        install_tool(&store, id, tool("echo")).await;
        assert!(store
            .set_prompt_route(id, "phantom", crate::PromptRoutePatch::default())
            .await
            .is_err());
        assert!(store
            .set_resource_route(
                id,
                "phantom://resource",
                crate::ResourceRoutePatch::default()
            )
            .await
            .is_err());
        assert!(store
            .set_resource_template_route(
                id,
                "phantom://{value}",
                crate::ResourceTemplateRoutePatch::default()
            )
            .await
            .is_err());
        store
            .set_tool_route(
                id,
                "echo",
                ToolRoutePatch::default()
                    .with_display_name("friendly-echo")
                    .with_description("A friendly echo"),
            )
            .await
            .unwrap();
        store.disable_tool(id, "echo").await.unwrap();
        let tool_rule = store.get_tool_route(id, "echo").await.unwrap().unwrap();
        assert_eq!(tool_rule.common.enabled, Some(false));
        assert_eq!(
            tool_rule.common.display_name.as_deref(),
            Some("friendly-echo")
        );

        let (enable, disable) = tokio::join!(
            store.enable_tool(id, "echo"),
            store.disable_tool(id, "echo")
        );
        enable.unwrap();
        disable.unwrap();
        assert!(store.get_tool_route(id, "echo").await.unwrap().is_some());
        assert_eq!(
            tool_rule.common.description.as_deref(),
            Some("A friendly echo")
        );
        std::fs::remove_file(path).ok();
    }

    // -----------------------------------------------------------------------
    // Round-6 adoption: binding-world ownership regressions (dashi probes).
    // Helpers observe the three durable surfaces of one binding: the config
    // file generation, the KV definition generation and the live instance.
    // -----------------------------------------------------------------------

    use crate::kv::entity::event_faults as faults6;
    use std::sync::atomic::Ordering::SeqCst as Seq6;

    fn r6_options(path: &str, ns: &str) -> StoreOptions {
        StoreOptions {
            config_path: Some(path.to_string()),
            store: Some(JsonStoreConfig::shared_memory()),
            namespace: Some(ns.to_string()),
            diagnostics: None,
            panel: PanelRole::ControlPanel,
        }
    }

    /// Store binding at generation 1 (file seeded with a legacy 777 that the
    /// first declare replaces), agent-1 co-declared, queue drained.
    async fn r6_setup(tag: &str) -> (Arc<MCPStore>, String, String) {
        faults6::reset();
        let path = temp_config_path();
        let ns = format!("rr4-r6-{tag}-{}", uuid::Uuid::new_v4());
        let a = MCPStore::setup_with_options(r6_options(&path, &ns)).unwrap();
        let mut config = native_config(ScopeDeclarations {
            store: Some(descriptor(serde_json::json!({"args": ["--first"]}))),
            agents: HashMap::from([("agent-1".to_string(), descriptor(serde_json::json!({})))]),
        });
        config.mcpstore.as_mut().unwrap().scopes.store.as_mut().unwrap().generation = 777;
        a.add_service("svc", config).await.unwrap();
        wait_queue_drained(&a, 5).await;
        assert_eq!(store_scope_generation(&a, "svc").await, 1);
        assert_eq!(counter_generation(&a, "svc").await, Some(1));
        assert_eq!(r6_file(&a), Some(1));
        (a, path, ns)
    }

    /// Generation of the file's Store scope, tolerating a stripped entry:
    /// the plain-seed regression asserts the echo is GONE from the file,
    /// which would panic the strict r6_file index.
    fn r6_file_opt(a: &MCPStore) -> Option<u64> {
        a.kernel
            .control
            .config_manager
            .load()
            .ok()
            .and_then(|config| config.mcp_servers.get("svc").cloned())
            .and_then(|server| server.scopes().store.map(|d| d.generation))
    }

    fn r6_file(a: &MCPStore) -> Option<u64> {
        a.kernel
            .control
            .config_manager
            .load()
            .unwrap()
            .mcp_servers["svc"]
            .scopes()
            .store
            .map(|d| d.generation)
    }

    async fn r6_kv(a: &MCPStore) -> Option<u64> {
        a.show_config_entry()
            .await
            .unwrap()
            .mcp_servers["svc"]
            .scopes()
            .store
            .map(|d| d.generation)
    }

    async fn r6_instance(a: &MCPStore, scope: ScopeRef) -> bool {
        a.kv()
            .get_entity("service_instances", &instance_id("svc", scope).to_string())
            .await
            .unwrap()
            .is_some()
    }

    async fn r6_observe(a: &MCPStore, label: &str) {
        let registry = a
            .kernel
            .control
            .registry
            .find_instance(instance_id("svc", store_scope()))
            .await;
        eprintln!(
            "[dashi] {label} file={:?} kv={:?} counter={:?} registry={} store_instance={} agent_instance={} calls={}",
            r6_file(a),
            r6_kv(&a).await,
            counter_generation(a, "svc").await,
            registry.is_some(),
            r6_instance(a, store_scope()).await,
            r6_instance(a, agent_scope("agent-1")).await,
            faults6::CALLS.load(Seq6)
        );
    }

    fn r6_freeze(path: &str) -> std::fs::Permissions {
        let permissions = std::fs::metadata(path).unwrap().permissions();
        let mut frozen = permissions.clone();
        frozen.set_readonly(true);
        std::fs::set_permissions(path, frozen).unwrap();
        permissions
    }

    async fn r6_wait_park() {
        tokio::time::timeout(Duration::from_secs(8), async {
            while faults6::UNBIND_PARKED.load(Seq6) == 0 {
                tokio::time::sleep(Duration::from_millis(3)).await;
            }
        })
        .await
        .unwrap();
    }

    /// The unbind parks (file section for `file`, instance teardown for
    /// `instance`), a successor patch rebuilds the binding at generation 2 on
    /// every surface while it sits there, and the released holder must leave
    /// the successor's world untouched on all three surfaces.
    ///
    /// `successor_parks_on_binding_domain`: windows inside the serial binding
    /// section hold the same mutex the re-declare takes, so the successor's
    /// patch stays parked until the sweep releases; windows before the
    /// section (the file stop) let the successor complete inside the park and
    /// exercise the ownership gates against a finished successor.
    async fn r6_alpha(tag: &str, successor_parks_on_binding_domain: bool) {
        let _guard = super::shared_store_test_guard().lock().await;
        let (a, path, _) = r6_setup(tag).await;
        faults6::HOLD_UNBIND.store(1, Seq6);
        let owner = a.clone();
        let remove = tokio::spawn(async move {
            owner
                .remove_service_scope("svc", &store_scope())
                .await
        });
        r6_wait_park().await;
        assert_eq!(r6_kv(&a).await, None);
        r6_observe(&a, &format!("{tag} parked")).await;
        let parked_patch = if successor_parks_on_binding_domain {
            let patcher = a.clone();
            let patch = tokio::spawn(async move {
                patcher
                    .patch_service_scope_auth("svc", &store_scope(), None, None)
                    .await
            });
            tokio::time::sleep(Duration::from_millis(200)).await;
            // The holder stripped the gen-1 file entry before parking; a
            // parked re-declare leaves the file stripped, a completed one
            // would have re-saved it at generation 2.
            assert_eq!(
                r6_file(&a),
                None,
                "the re-declare must stay parked on the serial binding domain"
            );
            r6_observe(&a, &format!("{tag} patch parked on the binding domain"))
                .await;
            Some(patch)
        } else {
            a.patch_service_scope_auth("svc", &store_scope(), None, None)
                .await
                .unwrap();
            assert_eq!(r6_kv(&a).await, Some(2));
            assert_eq!(r6_file(&a), Some(2));
            assert!(r6_instance(&a, store_scope()).await);
            r6_observe(&a, &format!("{tag} patch done")).await;
            None
        };
        faults6::HOLD_UNBIND.store(0, Seq6);
        eprintln!("[dashi] {tag} unbind result={:?}", remove.await.unwrap());
        if let Some(patch) = parked_patch {
            patch.await.unwrap().unwrap();
            assert_eq!(r6_kv(&a).await, Some(2));
            assert_eq!(r6_file(&a), Some(2));
            assert!(r6_instance(&a, store_scope()).await);
            r6_observe(&a, &format!("{tag} patch landed after release"))
                .await;
        }
        wait_queue_drained(&a, 8).await;
        r6_observe(&a, &format!("{tag} drained")).await;
        let before = (
            r6_file(&a),
            r6_kv(&a).await,
            r6_instance(&a, store_scope()).await,
            r6_instance(&a, agent_scope("agent-1")).await,
        );
        a.load_from_config().await.unwrap();
        r6_observe(&a, &format!("{tag} reseed")).await;
        let reloaded = r6_kv(&a).await;
        std::fs::remove_file(path).unwrap();
        assert_eq!(
            before,
            (Some(2), Some(2), true, true),
            "successor must survive on all surfaces"
        );
        assert!(reloaded.is_some());
    }

    #[tokio::test]
    async fn dashi_ab_alpha_file() {
        r6_alpha("file", false).await;
    }

    #[tokio::test]
    async fn dashi_ab_alpha_instance() {
        r6_alpha("instance", true).await;
    }

    /// The sweep section holds the serial binding domain: a re-declare
    /// started inside it stays parked on the binding mutex until the sweep
    /// releases, and its rebuilt world (file, KV definition, store instance,
    /// sibling agent instance) must be fully intact afterwards.
    #[tokio::test]
    async fn dashi_ab_alpha_sweep() {
        r6_alpha("sweep", true).await;
    }

    /// The sweep gate passing must not end the ownership proof: a re-declare
    /// started after the gate read is parked on the serial binding domain
    /// until the whole teardown (live surfaces, projections) has finished,
    /// and only then rebuilds — every surface of its world must survive.
    #[tokio::test]
    async fn dashi_ab_alpha_postgate() {
        r6_alpha("postgate", true).await;
    }

    /// An aborted allocation (generation allocated, durable writes never
    /// landed) is NOT a published successor: the unbind that committed the
    /// removal still owns the world and must clean the file and the instance.
    #[tokio::test]
    async fn dashi_g_aborted_allocation() {
        let _guard = super::shared_store_test_guard().lock().await;
        let (a, path, _) = r6_setup("allocation").await;
        let original = r6_freeze(&path);
        let failed = a
            .patch_service_scope_auth("svc", &store_scope(), None, None)
            .await
            .unwrap_err();
        eprintln!("[dashi] allocation failed before declaration publication: {failed}");
        std::fs::set_permissions(&path, original).unwrap();
        r6_observe(&a, "allocation failed patch").await;
        assert_eq!(r6_kv(&a).await, Some(1));
        a.remove_service_scope("svc", &store_scope()).await.unwrap();
        wait_queue_drained(&a, 5).await;
        r6_observe(&a, "allocation successful unbind").await;
        let result = (
            r6_file(&a),
            r6_kv(&a).await,
            r6_instance(&a, store_scope()).await,
        );
        a.load_from_config().await.unwrap();
        r6_observe(&a, "allocation reseed").await;
        std::fs::remove_file(path).unwrap();
        assert_eq!(
            (result, r6_kv(&a).await),
            ((None, None, false), None),
            "an unused generation is not a live successor"
        );
    }

    /// The seed entry must flush the generations register_configured_
    /// definition assigned back into the file: a native file whose entry was
    /// rewritten while the daemon was down must not keep showing the stale
    /// generation an unbind will not match (and a later seed must not
    /// resurrect the binding from it).
    #[tokio::test]
    async fn dashi_ab_beta_native_seed() {
        let _guard = super::shared_store_test_guard().lock().await;
        let (a, path, _) = r6_setup("seed").await;
        a.remove_service("svc").await.unwrap();
        a.add_service("svc", native_config(ScopeDeclarations::store_only()))
            .await
            .unwrap();
        wait_queue_drained(&a, 5).await;
        r6_observe(&a, "native after public remove + add").await;
        assert_eq!(
            (
                r6_file(&a),
                r6_kv(&a).await,
                counter_generation(&a, "svc").await
            ),
            (Some(2), Some(2), Some(2))
        );
        a.load_from_config().await.unwrap();
        r6_observe(&a, "native after first load").await;
        a.remove_service_scope("svc", &store_scope()).await.unwrap();
        wait_queue_drained(&a, 5).await;
        r6_observe(&a, "native unbind returned Ok").await;
        let after = (r6_file(&a), r6_kv(&a).await);
        a.load_from_config().await.unwrap();
        r6_observe(&a, "native after second load").await;
        std::fs::remove_file(path).unwrap();
        assert_eq!(
            (after, r6_kv(&a).await),
            ((None, None), None),
            "resurrection after native seed"
        );
    }

    /// A plain third-party file entry has no _mcpstore extension: its
    /// implicit store binding still needs a real allocated identity, and the
    /// unbind must reach the file so a restart cannot resurrect it.
    #[tokio::test]
    async fn dashi_ab_beta_plain_seed() {
        let _guard = super::shared_store_test_guard().lock().await;
        faults6::reset();
        let path = temp_config_path();
        let ns = format!("rr4-r6-plain-{}", uuid::Uuid::new_v4());
        let a = MCPStore::setup_with_options(r6_options(&path, &ns)).unwrap();
        std::fs::write(
            &path,
            serde_json::json!({"mcpServers": {"svc": {"command": "fixture-command", "args": ["--old"]}}})
                .to_string(),
        )
        .unwrap();
        a.load_from_config().await.unwrap();
        let first = (r6_kv(&a).await, counter_generation(&a, "svc").await);
        r6_observe(&a, "plain after first load").await;
        a.remove_service_scope("svc", &store_scope()).await.unwrap();
        wait_queue_drained(&a, 5).await;
        r6_observe(&a, "plain unbind returned Ok").await;
        let after = (r6_file(&a), r6_kv(&a).await);
        a.load_from_config().await.unwrap();
        r6_observe(&a, "plain after second load").await;
        std::fs::remove_file(path).unwrap();
        assert_eq!(
            (first, after, r6_kv(&a).await),
            ((Some(1), Some(1)), (None, None), None),
            "implicit Store needs identity and durable unbind"
        );
    }

    async fn r6_pending(a: &MCPStore, check: impl Fn(&serde_json::Value) -> bool) -> (String, serde_json::Value) {
        let until = Instant::now() + Duration::from_secs(8);
        loop {
            let queue = a.kv().get_all_entities_async("service_events").await.unwrap();
            if let Some(pair) = queue.into_iter().find(|(_, v)| check(v)) {
                return pair;
            }
            assert!(Instant::now() < until, "pending state never observed");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// A remove_scope whose definition commit landed but whose file sync hit
    /// a transient failure must resume through the committed-sync stamp: the
    /// backoff value carries the debt (either from the landed stamp write or
    /// retained in memory when it failed), the resumed claim runs ONLY the
    /// sync half, and no second unbind is ever executed or dead-lettered.
    async fn r6_gamma(tag: &str, freeze: bool) {
        let _guard = super::shared_store_test_guard().lock().await;
        let (a, path, _) = r6_setup(tag).await;
        let original = freeze.then(|| r6_freeze(&path));
        let actor = a.clone();
        let remove = tokio::spawn(async move {
            actor
                .remove_service_scope("svc", &store_scope())
                .await
        });
        if let Some(permissions) = original {
            let (_, q) = r6_pending(&a, |v| {
                v["attempts"] == 1 && v.get("claim_unix_ms").is_none()
            })
            .await;
            r6_observe(&a, &format!("{tag} backoff")).await;
            assert!(
                q["committed_sync"].is_object(),
                "backoff value must carry the committed-pending debt"
            );
            assert_eq!(r6_kv(&a).await, None);
            assert_eq!(r6_file(&a), Some(1));
            assert_eq!(faults6::CALLS.load(Seq6), 1);
            std::fs::set_permissions(&path, permissions).unwrap();
        }
        let result = remove.await.unwrap();
        eprintln!("[dashi] {tag} reply={result:?}");
        wait_queue_drained(&a, 10).await;
        r6_observe(&a, &format!("{tag} drained")).await;
        let final_state = (
            faults6::CALLS.load(Seq6),
            r6_file(&a),
            r6_kv(&a).await,
            r6_instance(&a, store_scope()).await,
            a.kv()
                .get_all_entities_async("service_event_failures")
                .await
                .unwrap()
                .len(),
        );
        a.load_from_config().await.unwrap();
        r6_observe(&a, &format!("{tag} reseed")).await;
        std::fs::remove_file(path).unwrap();
        assert_eq!(
            (final_state, r6_kv(&a).await),
            ((1, None, None, false, 0), None),
            "sync must resume without executing a second unbind"
        );
        assert!(r6_instance(&a, agent_scope("agent-1")).await);
    }

    #[tokio::test]
    async fn dashi_g_resume() {
        r6_gamma("resume", true).await;
    }

    #[tokio::test]
    async fn dashi_g_no_stamp_file_ok() {
        r6_gamma("nostamp", false).await;
    }

    #[tokio::test]
    async fn dashi_g_no_stamp_file_fails() {
        r6_gamma("nostamp", true).await;
    }

    fn r6_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    /// A real control-panel startup (fresh runtime over the same shared
    /// store) while a committed-pending unbind sits in the queue: the seed
    /// must NOT re-register the file's stale echo (that would resurrect the
    /// binding at a fresh generation the queued sync can never clean), and
    /// the resumed event finishes exactly the owed sync with no second
    /// business execution.
    #[test]
    fn dashi_g_restart_after_real_stamp() {
        let _guard = super::shared_store_test_guard().blocking_lock();
        let (path, ns, key) = r6_runtime().block_on(async {
            let (a, path, ns) = r6_setup("crash").await;
            faults6::HOLD_UNBIND.store(1, Seq6);
            let actor = a.clone();
            tokio::spawn(async move {
                actor
                    .remove_service_scope("svc", &store_scope())
                    .await
            });
            r6_wait_park().await;
            let (key, q) = r6_pending(&a, |v| {
                v["committed_sync"]["deleted_generation"] == 1
            })
            .await;
            assert!(q.get("claim_unix_ms").is_some());
            assert_eq!(r6_kv(&a).await, None);
            assert_eq!(r6_file(&a), Some(1));
            r6_observe(&a, "crash before runtime destroyed").await;
            (path, ns, key)
        });
        faults6::HOLD_UNBIND.store(0, Seq6);
        r6_runtime().block_on(async {
            let b = MCPStore::setup_with_options(r6_options(&path, &ns)).unwrap();
            let before = b
                .kv()
                .get_entity("service_events", &key)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(before["committed_sync"]["deleted_generation"], 1);
            assert_eq!(r6_kv(&b).await, None);
            b.load_from_config().await.unwrap();
            r6_observe(&b, "crash real startup before lease expiry").await;
            wait_queue_drained(&b, 12).await;
            r6_observe(&b, "crash recovered and drained").await;
            let recovered = (
                faults6::CALLS.load(Seq6),
                r6_file(&b),
                r6_kv(&b).await,
                r6_instance(&b, store_scope()).await,
            );
            std::fs::remove_file(path).unwrap();
            assert_eq!(
                recovered,
                (1, None, None, false),
                "pending stamp must survive a real control-panel startup"
            );
            assert!(r6_instance(&b, agent_scope("agent-1")).await);
        });
    }

    /// A plain legacy file (no _mcpstore extension) whose implicit Store
    /// binding is owed a committed-pending sync must be stripped by the
    /// seed exactly like an explicit-extension echo: the schema still
    /// declares the Store scope, so registering the plain entry would
    /// materialize a fresh generation the queued sync can never clean and
    /// the binding would resurrect on every restart.
    #[test]
    fn dashi_g_restart_after_plain_stamp() {
        let _guard = super::shared_store_test_guard().blocking_lock();
        let (path, ns, key) = r6_runtime().block_on(async {
            let (a, path, ns) = r6_setup("plainstamp").await;
            faults6::HOLD_UNBIND.store(1, Seq6);
            let actor = a.clone();
            tokio::spawn(async move {
                actor
                    .remove_service_scope("svc", &store_scope())
                    .await
            });
            r6_wait_park().await;
            let (key, q) = r6_pending(&a, |v| {
                v["committed_sync"]["deleted_generation"] == 1
            })
            .await;
            assert!(q.get("claim_unix_ms").is_some());
            assert_eq!(r6_kv(&a).await, None);
            assert_eq!(r6_file(&a), Some(1));
            (path, ns, key)
        });
        faults6::HOLD_UNBIND.store(0, Seq6);
        // The restart sees a plain legacy file: the generation-1 echo
        // without its _mcpstore extension, still owed its sync.
        let mut raw: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        raw["mcpServers"]["svc"]
            .as_object_mut()
            .unwrap()
            .remove("_mcpstore");
        std::fs::write(&path, serde_json::to_string(&raw).unwrap()).unwrap();
        r6_runtime().block_on(async {
            let b = MCPStore::setup_with_options(r6_options(&path, &ns)).unwrap();
            assert_eq!(r6_kv(&b).await, None);
            b.load_from_config().await.unwrap();
            wait_queue_drained(&b, 12).await;
            let recovered = (
                faults6::CALLS.load(Seq6),
                r6_file_opt(&b),
                r6_kv(&b).await,
                r6_instance(&b, store_scope()).await,
            );
            std::fs::remove_file(path).unwrap();
            assert_eq!(
                recovered,
                (1, None, None, false),
                "a plain legacy echo with a committed-pending debt must not resurrect"
            );
        });
    }

    /// Cross-lease race: a dispossessed holder (A) parks with its in-memory
    /// rejection while a successor pane (B) takes the lapsed lease, decides
    /// the same key and wins the stamp. Whatever B's dead-letter write does
    /// afterwards, A must return without writing anything: the final record
    /// and its finished time stay exactly B's, and A's post-win write count
    /// is zero.
    async fn r6_delta(keep: bool) {
        let _guard = super::shared_store_test_guard().lock().await;
        let (a, path, ns) = r6_setup("delta").await;
        a.remove_service_scope("svc", &store_scope()).await.unwrap();
        wait_queue_drained(&a, 5).await;
        faults6::HOLD_UNBIND.store(1, Seq6);
        let caller = a.clone();
        let task = tokio::spawn(async move {
            caller
                .remove_service_scope("svc", &store_scope())
                .await
        });
        r6_wait_park().await;
        let (key, q) = r6_pending(&a, |v| v.get("claim_unix_ms").is_some()).await;
        assert_eq!(faults6::CALLS.load(Seq6), 2);
        assert!(q.get("outcome").is_none());
        assert_eq!(faults6::DL.load(Seq6), 0);
        eprintln!("[dashi] delta keep={keep} A parked original claim {key} {q}");
        if keep {
            faults6::MODE.store(faults6::FAIL_DL, Seq6);
        }
        let b = MCPStore::setup_with_options(r6_options(&path, &ns)).unwrap();
        faults6::B.store(b.kv() as *const _ as usize, Seq6);
        let winner = if keep {
            let (k, d) = r6_pending(&b, |v| {
                v["outcome"] == "rejected" && v.get("next_backfill_unix_ms").is_some()
            })
            .await;
            assert_eq!(k, key);
            assert!(b
                .kv()
                .get_entity("service_event_failures", &key)
                .await
                .unwrap()
                .is_none());
            d
        } else {
            wait_queue_drained(&b, 10).await;
            b.kv()
                .get_entity("service_event_failures", &key)
                .await
                .unwrap()
                .unwrap()
        };
        assert_eq!(winner["outcome"], "rejected");
        assert_eq!(faults6::CALLS.load(Seq6), 3);
        let initial_dl = faults6::DL.load(Seq6);
        let elapsed =
            winner["finished_unix_ms"].as_i64().unwrap() - q["claim_unix_ms"].as_i64().unwrap();
        assert!(elapsed >= 5000);
        eprintln!("[dashi] B winner keep={keep} after={elapsed}ms record={winner}");
        faults6::HOLD_UNBIND.store(0, Seq6);
        let _ = task.await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while !faults6::OLD_DONE.load(Seq6) {
                tokio::time::sleep(Duration::from_millis(3)).await;
            }
        })
        .await
        .unwrap();
        eprintln!(
            "[dashi] keep={keep} A returned after CAS. DL attempts {} -> {}, stale DL/cleanup attempts={}",
            initial_dl,
            faults6::DL.load(Seq6),
            faults6::OLD_WRITES.load(Seq6)
        );
        assert_eq!(faults6::OLD_WRITES.load(Seq6), 0);
        assert_eq!(initial_dl, faults6::DL.load(Seq6));
        if keep {
            let still = a
                .kv()
                .get_entity("service_events", &key)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(still, winner);
        }
        faults6::MODE.store(0, Seq6);
        wait_queue_drained(&a, 9).await;
        let final_dl = a
            .kv()
            .get_entity("service_event_failures", &key)
            .await
            .unwrap()
            .unwrap();
        eprintln!("[dashi] delta keep={keep} final same-key record={final_dl}");
        for field in [
            "op",
            "service_name",
            "error_code",
            "error_message",
            "outcome",
            "attempts",
            "enqueued_unix_ms",
            "finished_unix_ms",
        ] {
            assert_eq!(winner[field], final_dl[field], "{field}");
        }
        assert_eq!(faults6::CALLS.load(Seq6), 3);
        assert!(r6_instance(&a, agent_scope("agent-1")).await);
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn dashi_de_delta_live_key() {
        r6_delta(true).await;
    }

    #[tokio::test]
    async fn dashi_de_delta_gone_key() {
        r6_delta(false).await;
    }

    /// The live holder's rejection survives a transient decision-stamp
    /// failure: the stamp is re-submitted on the same claim and lands with
    /// the decision time fixed at the in-memory decision moment — no
    /// business re-execution, no lease-expiry rerun, no time drift.
    #[tokio::test]
    async fn dashi_de_epsilon_unchanged() {
        let _guard = super::shared_store_test_guard().lock().await;
        let (a, path, _) = r6_setup("epsilon").await;
        a.remove_service_scope("svc", &store_scope()).await.unwrap();
        wait_queue_drained(&a, 5).await;
        faults6::MODE.store(faults6::FAIL_STAMP, Seq6);
        let actor = a.clone();
        let client = tokio::spawn(async move {
            actor
                .remove_service_scope("svc", &store_scope())
                .await
        });
        // The stamp failure is observable while the ring re-submits on the
        // same claim. Mid-flight, the rejection is already fixed in memory:
        // one business execution, decision time captured, dead letter
        // untouched.
        let (key, claim) = r6_pending(&a, |v| {
            v.get("claim_unix_ms").is_some() && faults6::STAMP.load(Seq6) > 0
        })
        .await;
        let first = faults6::FIRST_FINISHED.load(Seq6);
        assert!(first > 0);
        assert_eq!(faults6::CALLS.load(Seq6), 2);
        assert_eq!(faults6::DL.load(Seq6), 0);
        eprintln!(
            "[dashi] unchanged outage window key={key} claim={claim} stamp_failures={} calls=2 first_finished={first}",
            faults6::STAMP.load(Seq6)
        );
        // The outage clears inside the ring budget: a later re-submission
        // lands the SAME decision and the caller is consumed normally.
        faults6::MODE.store(0, Seq6);
        let reply = client.await.unwrap();
        eprintln!("[dashi] unchanged live holder client={reply:?}");
        let rejection = format!(
            "{}",
            reply.as_ref().err().expect("the caller must receive the rejection verdict")
        );
        assert!(
            rejection.contains("not declared") && rejection.contains("config_conflict"),
            "the live holder's own rejection must reach the caller, got: {rejection}"
        );
        wait_queue_drained(&a, 10).await;
        let (key, dl) = a
            .kv()
            .get_all_entities_async("service_event_failures")
            .await
            .unwrap()
            .into_iter()
            .next()
            .expect("the rejection must be durably readable");
        let last = dl["finished_unix_ms"].as_i64().unwrap();
        eprintln!(
            "[dashi] unchanged final calls={} first_finished={first} last_finished={last} diff={}ms key={key} record={dl}",
            faults6::CALLS.load(Seq6),
            last - first
        );
        std::fs::remove_file(path).unwrap();
        assert_eq!(
            (faults6::CALLS.load(Seq6), last),
            (2, first),
            "the same live consumer must preserve its rejection"
        );
    }

    /// The live holder's re-submission has no retry budget: an outage that
    /// outlasts any bounded window must not drop the decision, because the
    /// lease-expiry recovery would re-run the business op (a second unbind
    /// for an already-rejected event) and drift the completion time. The
    /// fault stays armed well past 10x100ms (the rejected bounded budget);
    /// once it clears inside the caller's 2s wait, the SAME holder lands
    /// the SAME decision and the caller receives the original rejection.
    #[tokio::test]
    async fn dashi_de_epsilon_extended_outage() {
        let _guard = super::shared_store_test_guard().lock().await;
        let (a, path, _) = r6_setup("epsilon").await;
        a.remove_service_scope("svc", &store_scope()).await.unwrap();
        wait_queue_drained(&a, 5).await;
        faults6::MODE.store(faults6::FAIL_STAMP, Seq6);
        let actor = a.clone();
        let client = tokio::spawn(async move {
            actor
                .remove_service_scope("svc", &store_scope())
                .await
        });
        let (key, claim) = r6_pending(&a, |v| {
            v.get("claim_unix_ms").is_some() && faults6::STAMP.load(Seq6) > 0
        })
        .await;
        let first = faults6::FIRST_FINISHED.load(Seq6);
        assert!(first > 0);
        assert_eq!(faults6::CALLS.load(Seq6), 2);
        assert_eq!(faults6::DL.load(Seq6), 0);
        eprintln!(
            "[dashi] extended outage key={key} claim={claim} first_finished={first}"
        );
        // Review-probe shape: hold the fault 1500ms past the first
        // observation - far beyond any bounded retry budget, still inside
        // the caller's 2s wait.
        tokio::time::sleep(Duration::from_millis(1500)).await;
        faults6::MODE.store(0, Seq6);
        let reply = client.await.unwrap();
        let rejection = format!(
            "{}",
            reply.as_ref().err().expect("the caller must receive the rejection verdict")
        );
        assert!(
            rejection.contains("not declared") && rejection.contains("config_conflict"),
            "the live holder's own rejection must reach the caller, got: {rejection}"
        );
        wait_queue_drained(&a, 10).await;
        let (dl_key, dl) = a
            .kv()
            .get_all_entities_async("service_event_failures")
            .await
            .unwrap()
            .into_iter()
            .next()
            .expect("the rejection must be durably readable");
        let last = dl["finished_unix_ms"].as_i64().unwrap();
        eprintln!(
            "[dashi] extended final calls={} first_finished={first} last_finished={last} diff={}ms key={dl_key}",
            faults6::CALLS.load(Seq6),
            last - first
        );
        std::fs::remove_file(path).unwrap();
        assert_eq!(
            (faults6::CALLS.load(Seq6), last),
            (2, first),
            "an outage beyond any bounded budget must not re-run the business or drift the decision"
        );
    }

    /// Control for the epsilon fix: with the stamp landing but the
    /// dead-letter and bookkeeping writes failing, the caller still learns
    /// the business reason and recovery backfills a record identical to the
    /// stamped decision.
    #[tokio::test]
    async fn dashi_de_epsilon_dl_fault() {
        let _guard = super::shared_store_test_guard().lock().await;
        let (a, path, _) = r6_setup("epsilon").await;
        a.remove_service_scope("svc", &store_scope()).await.unwrap();
        wait_queue_drained(&a, 5).await;
        faults6::MODE.store(faults6::FAIL_DL | faults6::FAIL_BOOK, Seq6);
        let err = a
            .remove_service_scope("svc", &store_scope())
            .await
            .unwrap_err();
        assert_eq!(err.code(), crate::error::FailureCode::ConfigConflict);
        let (key, stamp) = r6_pending(&a, |v| {
            v["outcome"] == "rejected" && faults6::BOOK.load(Seq6) > 0
        })
        .await;
        assert!(a
            .kv()
            .get_entity("service_event_failures", &key)
            .await
            .unwrap()
            .is_none());
        eprintln!("[dashi] DL and book failed, stamped key={key} {stamp}");
        faults6::MODE.store(0, Seq6);
        wait_queue_drained(&a, 8).await;
        let dl = a
            .kv()
            .get_entity("service_event_failures", &key)
            .await
            .unwrap()
            .unwrap();
        eprintln!("[dashi] backfilled calls={} key={key} {dl}", faults6::CALLS.load(Seq6));
        for field in [
            "error_code",
            "error_message",
            "outcome",
            "attempts",
            "finished_unix_ms",
        ] {
            assert_eq!(dl[field], stamp[field], "{field}");
        }
        assert_eq!(faults6::CALLS.load(Seq6), 2);
        std::fs::remove_file(path).unwrap();
    }

    /// Test isolation: the rejection-parking barrier is rr4-namespace
    /// scoped. A store with an unrelated namespace must never park on it.
    #[tokio::test]
    async fn dashi_de_unrelated_namespace() {
        let _guard = super::shared_store_test_guard().lock().await;
        faults6::reset();
        let path = temp_config_path();
        let a = MCPStore::setup_with_options(store_options(Some(path.clone()))).unwrap();
        a.add_service("svc", native_config(ScopeDeclarations::store_only()))
            .await
            .unwrap();
        a.remove_service_scope("svc", &store_scope()).await.unwrap();
        faults6::HOLD_UNBIND.store(1, Seq6);
        let actor = a.clone();
        let task = tokio::spawn(async move {
            actor
                .remove_service_scope("svc", &store_scope())
                .await
        });
        let deadline = Instant::now() + Duration::from_millis(500);
        while !task.is_finished()
            && faults6::UNBIND_PARKED.load(Seq6) == 0
            && Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(3)).await;
        }
        let parked = faults6::UNBIND_PARKED.load(Seq6);
        eprintln!(
            "[dashi] unrelated ns={} HOLD_UNBIND=1 parked={parked} caller_finished={}",
            a.namespace(),
            task.is_finished()
        );
        faults6::HOLD_UNBIND.store(0, Seq6);
        let reply = task.await.unwrap();
        eprintln!("[dashi] unrelated after release {reply:?}");
        std::fs::remove_file(path).unwrap();
        assert_eq!(
            parked, 0,
            "non-rr4 consumer must not park on a global rr4 test seam"
        );
    }

    /// The backfill bookkeeping write must stay a revision CAS: paused
    /// after its fresh read, a successor can recover and close the same key
    /// — and when the resumed holder's bookkeeping write finally runs, the
    /// closed key must NOT reappear.
    #[tokio::test]
    async fn dashi_book_after_cleanup() {
        let _guard = super::shared_store_test_guard().lock().await;
        let (a, path, ns) = r6_setup("book").await;
        a.remove_service_scope("svc", &store_scope()).await.unwrap();
        wait_queue_drained(&a, 5).await;
        faults6::BOOK_GATE.store(1, Seq6);
        faults6::MODE.store(faults6::FAIL_DL, Seq6);
        let err = a
            .remove_service_scope("svc", &store_scope())
            .await
            .unwrap_err();
        assert_eq!(err.code(), crate::error::FailureCode::ConfigConflict);
        let (key, stamp) = r6_pending(&a, |v| {
            v["outcome"] == "rejected" && faults6::BOOK_GATE.load(Seq6) == 2
        })
        .await;
        assert!(stamp.get("outcome_write_attempts").is_none());
        eprintln!("[dashi] A paused after fresh queue read, before bookkeeping write key={key} stamp={stamp}");
        faults6::MODE.store(0, Seq6);
        let options = r6_options(&path, &ns);
        let k = key.clone();
        let winner = tokio::task::spawn_blocking(move || {
            r6_runtime().block_on(async move {
                let b = MCPStore::setup_with_options(options).unwrap();
                wait_queue_drained(&b, 5).await;
                b.kv()
                    .get_entity("service_event_failures", &k)
                    .await
                    .unwrap()
                    .unwrap()
            })
        })
        .await
        .unwrap();
        assert_eq!(stamp["finished_unix_ms"], winner["finished_unix_ms"]);
        assert!(a
            .kv()
            .get_entity("service_events", &key)
            .await
            .unwrap()
            .is_none());
        eprintln!("[dashi] B has durably backfilled and removed the key, B runtime dropped. {winner}");
        faults6::BOOK_GATE.store(3, Seq6);
        tokio::time::timeout(Duration::from_secs(4), async {
            while faults6::BOOK_GATE.load(Seq6) < 4 {
                tokio::time::sleep(Duration::from_millis(3)).await;
            }
        })
        .await
        .unwrap();
        let observed = a.kv().get_entity("service_events", &key).await.unwrap();
        eprintln!("[dashi] public KV read after A bookkeeping, before A rescan: {observed:?}");
        faults6::BOOK_GATE.store(5, Seq6);
        wait_queue_drained(&a, 6).await;
        std::fs::remove_file(path).unwrap();
        assert_eq!(faults6::CALLS.load(Seq6), 2);
        assert!(
            observed.is_none(),
            "A restored a queue entity B had already closed"
        );
    }

    /// A committed-sync stamp that loses its queue CAS (another holder
    /// rewrote or closed the event on the expired claim) must leave a
    /// durable takeover record: the losing holder's in-memory stamp dies
    /// with it, its backoff write fails on the stale revision, and without
    /// the record a restart would re-seed the file echo the committed
    /// removal was supposed to clean. Real CAS loss, real file fault, real
    /// restart - the echo must not resurrect.
    #[tokio::test]
    async fn meishu_gamma_cas_loss_file_fails() {
        let _guard = super::shared_store_test_guard().lock().await;
        let (a, path, ns) = r6_setup("casloss").await;
        let original = r6_freeze(&path);
        faults6::HOLD_UNBIND.store(1, Seq6);
        let actor = a.clone();
        let task = tokio::spawn(async move {
            actor.remove_service_scope("svc", &store_scope()).await
        });
        r6_wait_park().await;
        assert_eq!(r6_kv(&a).await, None);
        assert_eq!(r6_file(&a), Some(1));

        // A has committed the definition but has not stamped the debt. B
        // takes the expired claim, observes the changed premise, and closes
        // the still-unstamped event stale. This makes A's stamp CAS lose.
        let b = MCPStore::setup_with_options(r6_options(&path, &ns)).unwrap();
        wait_queue_drained(&b, 10).await;
        assert!(a
            .kv()
            .get_all_entities_async("service_events")
            .await
            .unwrap()
            .is_empty());
        eprintln!("[meishu] B closed the unstamped expired claim before A's stamp");

        // The closer must record the committed-sync debt itself: the seed
        // must see it even while the original holder is still parked —
        // scheduling must never decide whether the file echo resurrects.
        let debts = a
            .kv()
            .get_all_entities_async("service_sync_debts")
            .await
            .unwrap();
        assert!(
            !debts.is_empty(),
            "the closer must derive and record the committed-sync debt itself, not wait for the parked holder"
        );
        eprintln!(
            "[meishu] durable debts recorded by the closer while A is parked: {}",
            debts.len()
        );

        faults6::HOLD_UNBIND.store(0, Seq6);
        let reply = task.await.unwrap();
        eprintln!("[meishu] A after stamp CAS loss and file failure: {reply:?}");
        std::fs::set_permissions(&path, original).unwrap();
        let before = (
            r6_file(&a),
            r6_kv(&a).await,
            r6_instance(&a, store_scope()).await,
        );
        a.load_from_config().await.unwrap();
        let after = r6_kv(&a).await;
        eprintln!("[meishu] before reseed={before:?}; after reseed={after:?}");
        std::fs::remove_file(path).unwrap();
        assert_eq!(
            (before, after),
            ((Some(1), None, true), None),
            "a lost committed-sync stamp must not strand the file debt"
        );
    }

    /// The crash-window belt: a taker that rewrites the claim on the expired
    /// lease and dies before any close leaves no closer to derive the debt.
    /// The dispossessed holder's own durable sync-debt record is then the
    /// only witness of the committed removal, and the seed must consume it
    /// instead of resurrecting the file echo.
    #[tokio::test]
    async fn dashi_gamma_debt_survives_an_abandoned_claim() {
        let _guard = super::shared_store_test_guard().lock().await;
        let (a, path, ns) = r6_setup("casloss-taker").await;
        let original = r6_freeze(&path);
        faults6::HOLD_UNBIND.store(1, Seq6);
        let actor = a.clone();
        let task = tokio::spawn(async move {
            actor.remove_service_scope("svc", &store_scope()).await
        });
        r6_wait_park().await;
        assert_eq!(r6_kv(&a).await, None);

        // The taker wins the claim with a raw revision CAS and dies before
        // any close: nothing will ever derive the debt from a close.
        let mut events = a
            .kv()
            .get_all_entities_async("service_events")
            .await
            .unwrap();
        if events.len() != 1 {
            panic!("expected exactly the queued unbind event, got {events:?}");
        }
        let (key, value) = events.drain().next().expect("len checked above");
        let (_, revision) = a
            .kv()
            .get_entity_with_revision("service_events", &key)
            .await
            .unwrap()
            .expect("the queued event must still exist");
        let mut claimed = value.clone();
        if let Some(object) = claimed.as_object_mut() {
            // The taker's lease outlives its death: the scan must keep
            // presuming a live holder (no stale close, no closer-side debt
            // derivation) for the whole probe window, so the dispossessed
            // holder's own record is the only witness.
            object.insert(
                "claim_unix_ms".to_string(),
                serde_json::json!(chrono::Utc::now().timestamp_millis() + 3_600_000),
            );
        }
        assert!(
            a.kv()
                .compare_and_put_entity_revision("service_events", &key, &revision, claimed)
                .await
                .unwrap()
                .is_some(),
            "the abandoned taker's claim rewrite must land"
        );
        eprintln!("[dashi] the taker rewrote the claim and died");

        faults6::HOLD_UNBIND.store(0, Seq6);
        let reply = task.await.unwrap();
        eprintln!("[dashi] A after the abandoned-claim stamp CAS loss: {reply:?}");
        // The caller's wait already returned, so the runtime only advances
        // the released holder when this body actually yields: poll for the
        // dispossessed holder's durable debt with real sleeps.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let debts = loop {
            let debts = a
                .kv()
                .get_all_entities_async("service_sync_debts")
                .await
                .unwrap();
            if !debts.is_empty() {
                break debts;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the dispossessed holder never recorded its durable sync debt"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        eprintln!("[dashi] durable debts after A released: {}", debts.len());
        std::fs::set_permissions(&path, original).unwrap();
        let before = (
            r6_file(&a),
            r6_kv(&a).await,
            r6_instance(&a, store_scope()).await,
        );
        a.load_from_config().await.unwrap();
        let after = r6_kv(&a).await;
        eprintln!("[dashi] before reseed={before:?}; after reseed={after:?}");
        std::fs::remove_file(path).unwrap();
        assert_eq!(
            (before, after),
            ((Some(1), None, true), None),
            "an abandoned claim must not strand the committed removal without its durable debt"
        );
    }

    /// The closer's debt names the generation frozen in the closed claim's
    /// own premise — immune to any successor completing in any process while
    /// the derivation is in flight. A third store instance (a separate
    /// ControlPlane, a stand-in for a separate process) re-declares inside
    /// the parked derivation window; the debt must still name the genuinely
    /// deleted generation 1 and the successor's gen-2 world must survive the
    /// reseed.
    #[tokio::test]
    async fn dashi_gamma_close_debt_records_the_deleted_generation() {
        let _guard = super::shared_store_test_guard().lock().await;
        let (a, path, ns) = r6_setup("casloss-trace").await;
        let original = r6_freeze(&path);
        faults6::HOLD_UNBIND.store(1, Seq6);
        let actor = a.clone();
        let task = tokio::spawn(async move {
            actor.remove_service_scope("svc", &store_scope()).await
        });
        r6_wait_park().await;
        assert_eq!(r6_kv(&a).await, None);

        // The closer (B) closes the expired unstamped claim; its derivation
        // parks before the debt write.
        let b = MCPStore::setup_with_options(r6_options(&path, &ns)).unwrap();
        let closer = b.clone();
        let closed = tokio::spawn(async move {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            loop {
                let events = closer
                    .kv()
                    .get_all_entities_async("service_events")
                    .await
                    .unwrap();
                if events
                    .values()
                    .any(|value| {
                        value.get("outcome").and_then(Value::as_str) == Some("stale")
                    })
                {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "the closer never closed the expired unstamped claim"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
        closed.await.unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while faults6::DERIVATION_PARKED.load(Seq6) == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "the closer's debt derivation never reached its park"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        // A third store instance (its own lock domain — nothing serializes it
        // against the closer, and nothing needs to) re-declares the binding
        // inside the parked derivation window.
        std::fs::set_permissions(&path, original).unwrap();
        let c = MCPStore::setup_with_options(r6_options(&path, &ns)).unwrap();
        c.patch_service_scope_auth("svc", &store_scope(), None, None)
            .await
            .unwrap();
        assert_eq!(r6_kv(&c).await, Some(2));
        assert_eq!(r6_file(&c), Some(2));

        faults6::HOLD_UNBIND.store(0, Seq6);
        let _ = task.await;
        // The closer writes the debt on its own task: drive it with real
        // sleeps (the read helpers below are sync-backed and never yield).
        // The debt's CONTENT is the discriminator — it comes from the claim
        // premise, never from a counter a successor could have advanced.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let debts = loop {
            let debts = b
                .kv()
                .get_all_entities_async("service_sync_debts")
                .await
                .unwrap();
            if !debts.is_empty() {
                break debts;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the closer never recorded its derived sync debt"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        let mut generations = debts
            .values()
            .filter_map(|value| {
                value
                    .get("committed_sync")
                    .and_then(|stamp| stamp.get("deleted_generation"))
                    .and_then(Value::as_u64)
            })
            .collect::<Vec<_>>();
        generations.sort_unstable();
        assert!(
            !generations.is_empty() && generations.iter().all(|&generation| generation == 1),
            "the debts must name the deleted generation 1, got {generations:?}"
        );
        wait_queue_drained(&b, 8).await;
        let before = (
            r6_file(&c),
            r6_kv(&c).await,
            r6_instance(&c, store_scope()).await,
        );
        c.load_from_config().await.unwrap();
        let after = r6_kv(&c).await;
        eprintln!("[dashi] before reseed={before:?}; after reseed={after:?}");
        std::fs::remove_file(path).unwrap();
        // Each re-declare takes a fresh generation, so the reseed surfaces a
        // new number — what matters is that the successor's binding survives
        // with its file and instance intact.
        assert_eq!(
            (before, after.map(|generation| generation >= 2)),
            ((Some(2), Some(2), true), Some(true)),
            "the successor's world must survive the closer's debt"
        );
    }

    /// A stale close whose binding is still alive at exactly the claimed
    /// generation was never committed: no debt may be derived, or the seed
    /// would strip the live binding's file echo on the next reseed.
    #[tokio::test]
    async fn dashi_gamma_stale_close_debt_names_only_the_claimed_generation() {
        let _guard = super::shared_store_test_guard().lock().await;
        let (a, path, _) = r6_setup("casloss-alive").await;
        let request = json!({
            "op": "remove_scope",
            "service_name": "svc",
            "scope": serde_json::to_value(store_scope()).unwrap(),
        });
        let stale_premise = premise_for(&a, "remove_scope", &request).await;
        // The world moves on while the claim is abandoned: a base-config
        // update re-projects the definition and the store binding leaves the
        // generation the claim locked (fresh generation 2).
        let mut updated = native_config(ScopeDeclarations::default());
        updated.mcpstore = None;
        updated.args = vec!["--base-moved".to_string()];
        a.update_service("svc", updated).await.unwrap();
        wait_queue_drained(&a, 8).await;
        assert_ne!(
            premise_for(&a, "remove_scope", &request).await,
            stale_premise,
            "the probe premise must actually move, else the event executes instead of closing stale"
        );
        let start = chrono::Utc::now().timestamp_millis();
        a.kv()
            .put_entity(
                "service_events",
                "alive-claim",
                json!({
                    "op": "remove_scope",
                    "service_name": "svc",
                    "scope": serde_json::to_value(store_scope()).unwrap(),
                    "enqueued_unix_ms": start,
                    "claim_unix_ms": start - 10_000,
                    "claim_premise": stale_premise,
                }),
            )
            .await
            .unwrap();
        wait_queue_drained(&a, 8).await;
        // The stale close derives the debt from the claim's OWN premise: the
        // locked generation 1, never the counter's current 2.
        let deadline = std::time::Instant::now() + Duration::from_secs(4);
        loop {
            let debts = a
                .kv()
                .get_all_entities_async("service_sync_debts")
                .await
                .unwrap();
            assert!(
                debts.len() <= 1,
                "one stale close must derive at most one sync debt, got {debts:?}"
            );
            if let Some(debt) = debts.get("svc:store:1:sync-debt") {
                assert_eq!(
                    debt["committed_sync"]["deleted_generation"],
                    json!(1),
                    "the debt must name the premise generation the claim locked, got {debt:?}"
                );
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the stale close must derive the premise-generation debt, got {debts:?}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        // And the rebound binding must survive a reseed with its file intact.
        a.load_from_config().await.unwrap();
        let alive = r6_kv(&a).await;
        let file = r6_file(&a);
        let residual = a
            .kv()
            .get_all_entities_async("service_sync_debts")
            .await
            .unwrap();
        std::fs::remove_file(path).unwrap();
        // The reseed re-declares the binding at a fresh generation (>= 2);
        // what matters is that the debt (generation 1) stripped nothing.
        assert!(
            file.zip(alive) == Some((file.unwrap(), alive.unwrap()))
                && file.is_some_and(|generation| generation >= 2)
                && alive.is_some_and(|generation| generation >= 2)
                && residual.is_empty(),
            "the rebound binding (generation >= 2) must survive the reseed and the debt be consumed, got (file={file:?}, kv={alive:?}, residual={residual:?})"
        );
    }

    /// A legacy-format claim (pre R11: no premise fingerprint) whose removal
    /// already committed must still leave a durable debt. The closer derives
    /// the deleted generation under the successor guard; the reseed must
    /// strip the stale file echo instead of resurrecting the binding.
    #[tokio::test]
    async fn dashi_gamma_legacy_committed_close_writes_the_debt() {
        let _guard = super::shared_store_test_guard().lock().await;
        let (a, path, _) = r6_setup("legacy-close").await;
        let deleted = a
            .kernel
            .control
            .commit_remove_service_scope(&a, "svc", &store_scope(), None)
            .await
            .unwrap();
        assert_eq!(deleted, 1);
        assert_eq!(r6_kv(&a).await, None);
        assert_eq!(r6_file(&a), Some(1));

        let start = chrono::Utc::now().timestamp_millis();
        a.kv()
            .put_entity(
                "service_events",
                "legacy-committed",
                json!({
                    "op": "remove_scope",
                    "service_name": "svc",
                    "scope": serde_json::to_value(store_scope()).unwrap(),
                    "enqueued_unix_ms": start,
                    "claim_unix_ms": start - 10_000,
                }),
            )
            .await
            .unwrap();
        wait_queue_drained(&a, 8).await;

        let deadline = std::time::Instant::now() + Duration::from_secs(4);
        let debts = loop {
            let debts = a
                .kv()
                .get_all_entities_async("service_sync_debts")
                .await
                .unwrap();
            if let Some(debt) = debts.get("svc:store:1:sync-debt") {
                assert_eq!(
                    debt["committed_sync"]["deleted_generation"],
                    json!(1),
                    "the legacy closer must name the counter's deleted generation, got {debt:?}"
                );
                break debts;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the legacy committed close never derived its sync debt, got {debts:?}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert_eq!(debts.len(), 1, "one committed removal owes one debt");

        a.load_from_config().await.unwrap();
        let alive = r6_kv(&a).await;
        let file = r6_file(&a);
        std::fs::remove_file(path).unwrap();
        assert_eq!(
            (file, alive),
            (None, None),
            "a committed legacy removal must not resurrect through the reseed, got (file={file:?}, kv={alive:?})"
        );
    }

    /// A successor that stands up INSIDE the legacy derivation window (after
    /// the first descriptor read, before the counter read) must not be
    /// stripped by the debt: the guard re-reads the descriptor and skips
    /// once the successor exists, because its declare overwrote the removed
    /// binding's file echo and the seed heals the file from KV identity.
    #[tokio::test]
    async fn dashi_gamma_legacy_close_spares_a_successor_in_the_derivation_window() {
        let _guard = super::shared_store_test_guard().lock().await;
        let (a, path, ns) = r6_setup("legacy-guard").await;
        let original = r6_freeze(&path);
        let deleted = a
            .kernel
            .control
            .commit_remove_service_scope(&a, "svc", &store_scope(), None)
            .await
            .unwrap();
        assert_eq!(deleted, 1);
        assert_eq!(r6_file(&a), Some(1));

        // Park the closer's legacy derivation after its first descriptor
        // read and before its counter read.
        faults6::HOLD_LEGACY.store(1, Seq6);
        let start = chrono::Utc::now().timestamp_millis();
        a.kv()
            .put_entity(
                "service_events",
                "legacy-guard-claim",
                json!({
                    "op": "remove_scope",
                    "service_name": "svc",
                    "scope": serde_json::to_value(store_scope()).unwrap(),
                    "enqueued_unix_ms": start,
                    "claim_unix_ms": start - 10_000,
                }),
            )
            .await
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while faults6::LEGACY_DERIVATION_PARKED.load(Seq6) == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "the closer's legacy derivation never reached its park"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        // A second store instance (its own lock domain) stands the successor
        // up inside the window: the seed materializes the echo's identity at
        // a fresh generation 2 and the counter moves past the read the
        // closer is about to make.
        std::fs::set_permissions(&path, original).unwrap();
        let b = MCPStore::setup_with_options(r6_options(&path, &ns)).unwrap();
        // The successor stands up through the same reseed an upgrade would
        // run: the echo's identity is materialized at a fresh generation 2
        // and the counter moves past the read the closer is about to make.
        b.load_from_config().await.unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if r6_kv(&b).await.is_some_and(|generation| generation >= 2) {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the successor never materialized on the second instance"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(r6_file(&b), Some(2));

        faults6::HOLD_LEGACY.store(0, Seq6);
        // The resumed closer must skip the debt: the descriptor is present.
        let deadline = std::time::Instant::now() + Duration::from_millis(1500);
        loop {
            let debts = a
                .kv()
                .get_all_entities_async("service_sync_debts")
                .await
                .unwrap();
            assert!(
                debts.is_empty(),
                "a successor inside the derivation window must not be stripped by a debt, got {debts:?}"
            );
            if std::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        wait_queue_drained(&b, 8).await;
        // The successor survives a reseed on all surfaces.
        b.load_from_config().await.unwrap();
        let alive = r6_kv(&b).await;
        let file = r6_file(&b);
        let residual = a
            .kv()
            .get_all_entities_async("service_sync_debts")
            .await
            .unwrap();
        std::fs::remove_file(path).unwrap();
        assert!(
            file.is_some_and(|generation| generation >= 2)
                && alive.is_some_and(|generation| generation >= 2)
                && residual.is_empty(),
            "the successor must survive the reseed with the file intact, got (file={file:?}, kv={alive:?}, residual={residual:?})"
        );
    }
}

async fn first_oauth_connection_returns_auth_required_without_network_retry() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let requests = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&requests);
    let server = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            observed.fetch_add(1, Ordering::SeqCst);
            let body = br#"{\"error\":\"unexpected network request\"}"#;
            let response = format!(
                "HTTP/1.1 500 Internal Server Error\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            let _ = socket.write_all(response.as_bytes()).await;
            let _ = socket.write_all(body).await;
        }
    });

    let path = temp_config_path();
    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: Some(path.clone()),
        store: Some(JsonStoreConfig::memory()),
        namespace: Some("test-first-oauth-auth-required".to_string()),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();
    let mut config = oauth_http_config();
    config.url = Some(format!("http://{addr}/mcp"));
    store.add_service("protected", config).await.unwrap();
    let instance_id = store_instance_id("protected");

    let error = store.connect_service(instance_id).await.unwrap_err();
    let transport_error = error;
    assert_eq!(
        transport_error.code(),
        crate::error::FailureCode::ConnectionAuthRequired
    );
    let crate::error::ErrorContext::Auth { required } = transport_error.context() else {
        panic!("expected auth context");
    };
    assert_eq!(required.instance_id, instance_id);
    assert_eq!(required.flow, crate::auth::AuthFlow::AuthorizationCode);
    assert_eq!(required.scopes, vec!["tools.read"]);
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert_eq!(requests.load(Ordering::SeqCst), 0);

    let state = store
        .kernel
        .control
        .state
        .get(instance_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(state.phase, crate::state::RuntimePhase::Stopped);
    assert_eq!(state.recovery, crate::state::RecoveryState::Idle);
    assert_eq!(state.failure, None);
    assert_eq!(
        store.auth_status(instance_id).await,
        crate::auth::AuthStatus::Unauthenticated
    );

    server.abort();
    std::fs::remove_file(path).ok();
}

#[tokio::test]
async fn data_plane_closes_only_connections_started_by_this_process() {
    let source_path = temp_config_path();
    let source = MCPStore::setup_with_options(StoreOptions {
        config_path: Some(source_path.clone()),
        store: Some(JsonStoreConfig::memory()),
        namespace: Some(format!("ephemeral-{}", uuid::Uuid::new_v4())),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();
    let spec = || {
        serde_json::json!({
            "openapi": "3.0.0",
            "info": {"title": "fixture", "version": "1.0"},
            "paths": {
                "/ping": {"get": {"operationId": "ping"}}
            }
        })
    };
    source
        .import_openapi_service_from_spec("owned", "memory://owned", spec())
        .await
        .unwrap();
    source
        .import_openapi_service_from_spec("other", "memory://other", spec())
        .await
        .unwrap();
    source
        .connect_service(store_instance_id("other"))
        .await
        .unwrap();

    let db = MCPStore::setup_with_options(StoreOptions {
        config_path: None,
        store: Some(JsonStoreConfig::shared_memory()),
        namespace: Some(format!("ephemeral-db-{}", uuid::Uuid::new_v4())),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .unwrap();
    copy_cache_snapshot(&source, &db).await;
    db.load_from_db().await.unwrap();
    let owned_id = store_instance_id("owned");
    let other_id = store_instance_id("other");
    db.ensure_instance_connected(owned_id).await.unwrap();

    db.close_local_connections().await;

    // Column semantics: owned sees this node's own column (Stopped); other's authoritative state lives in the control column
    let owned = db
        .kernel
        .control
        .state
        .get(owned_id)
        .await
        .unwrap()
        .unwrap();
    let other = db
        .kernel
        .control
        .state
        .get_display(other_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(owned.phase, crate::state::RuntimePhase::Stopped);
    assert_eq!(other.phase, crate::state::RuntimePhase::Running);
    assert!(db.kernel.runtime.local_connections.read().await.is_empty());

    std::fs::remove_file(source_path).ok();
}

#[cfg(test)]
mod swap_and_cache_tests {
    use super::*;
    use crate::store::JsonStoreConfig;

    #[tokio::test]
    async fn swap_store_migrates_data_to_new_memory_store() {
        let path = temp_config_path();
        let store = MCPStore::setup_with_options(StoreOptions {
            config_path: Some(path.clone()),
            store: Some(JsonStoreConfig::memory()),
            namespace: Some("swap-test".to_string()),
            diagnostics: None,
            panel: PanelRole::ControlPanel,
        })
        .unwrap();

        store.add_service("svc-a", stdio_config()).await.unwrap();
        store.add_service("svc-b", stdio_config()).await.unwrap();

        // Swap to a new MemoryStore.
        let config = crate::store::store_config::MemoryStoreConfig;
        let result = store.swap_store(&config).await.unwrap();

        assert_eq!(result.target_store, "memory");
        assert!(result.copied > 0);

        // Data should exist in the new store.
        let entity = store
            .kv()
            .get_entity("service_definitions", "svc-a")
            .await
            .unwrap();
        assert!(entity.is_some(), "service svc-a must survive swap");

        let entity_b = store
            .kv()
            .get_entity("service_definitions", "svc-b")
            .await
            .unwrap();
        assert!(entity_b.is_some(), "service svc-b must survive swap");

        std::fs::remove_file(path).ok();
    }

    #[tokio::test]
    async fn swap_store_uses_online_feed_for_memory_store() {
        let path = temp_config_path();
        let store = MCPStore::setup_with_options(StoreOptions {
            config_path: Some(path.clone()),
            store: Some(JsonStoreConfig::memory()),
            namespace: Some("online-swap".to_string()),
            diagnostics: None,
            panel: PanelRole::ControlPanel,
        })
        .unwrap();
        store
            .add_service("online-svc", stdio_config())
            .await
            .unwrap();

        let target = crate::store::store_config::MemoryStoreConfig;
        let result = store.swap_store(&target).await.unwrap();

        assert!(result.online);
        assert!(store
            .kv()
            .get_entity("service_definitions", "online-svc")
            .await
            .unwrap()
            .is_some());
        std::fs::remove_file(path).ok();
    }

    #[tokio::test]
    async fn store_identity_separates_stores_and_namespaces() {
        let path = temp_config_path();
        let options = |namespace: &str| StoreOptions {
            config_path: Some(path.clone()),
            store: Some(JsonStoreConfig::memory()),
            namespace: Some(namespace.to_string()),
            diagnostics: None,
            panel: PanelRole::ControlPanel,
        };
        let first = MCPStore::setup_with_options(options("tenant-a")).unwrap();
        let second = MCPStore::setup_with_options(options("tenant-a")).unwrap();
        let third = MCPStore::setup_with_options(options("tenant-b")).unwrap();
        assert_eq!(first.store_identity().await, second.store_identity().await);
        assert_ne!(first.store_identity().await, third.store_identity().await);

        std::fs::remove_file(path).ok();
    }

    #[tokio::test]
    async fn swap_store_memory_to_redis_db9_and_back() {
        let Ok(url) = std::env::var("MCPSTORE_TEST_REDIS_URL") else {
            return;
        };
        let path = temp_config_path();
        let store = MCPStore::setup_with_options(StoreOptions {
            config_path: Some(path.clone()),
            store: Some(JsonStoreConfig::memory()),
            namespace: Some(format!("swap-db9-{}", uuid::Uuid::new_v4())),
            diagnostics: None,
            panel: PanelRole::ControlPanel,
        })
        .unwrap();
        store
            .add_service("redis-svc", stdio_config())
            .await
            .unwrap();

        let target = RedisStoreConfig::new(url);
        let result = store.swap_store(&target).await.unwrap();
        assert!(result.online);
        assert!(store
            .kv()
            .get_entity("service_definitions", "redis-svc")
            .await
            .unwrap()
            .is_some());

        let result = store.swap_store(&MemoryStoreConfig).await.unwrap();
        assert!(store
            .kv()
            .get_entity("service_definitions", "redis-svc")
            .await
            .unwrap()
            .is_some());
        std::fs::remove_file(path).ok();
    }

    /// The shm migration suite: real backing file, explicit 0700 directory
    /// (shm rejects group/world-writable parents) and a retention ring wide
    /// enough to hold every change between the copy point and the barrier —
    /// a narrower ring would expire the barrier cursor and the migration
    /// would legitimately fail.
    #[cfg(unix)]
    mod shm_swap {
        use super::*;
        use crate::kv::KvLayerManager;
        use openkeyv::AsyncChangeFeed;
        use std::os::unix::fs::PermissionsExt;

        fn shm_swap_target(tag: &str) -> (JsonStoreConfig, std::path::PathBuf) {
            // One private subdirectory per test: cleanup can't race siblings
            // running in parallel, and 0700 satisfies the shm permission check.
            let dir = std::env::temp_dir()
                .join(format!("mcpstore-shm-swap-{}", std::process::id()))
                .join(tag);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
            let path = dir.join("store.shm");
            let _ = std::fs::remove_file(&path);
            let config = JsonStoreConfig::new(
                "shm",
                serde_json::json!({
                    "path": path.to_str().unwrap(),
                    "mode": "create",
                    "capacity_bytes": 16 * 1024 * 1024,
                    "index_entries": 4096,
                    "change_retention": 2048,
                }),
            );
            (config, path)
        }

        #[tokio::test]
        async fn swap_store_to_shm_preserves_thousand_concurrent_writes() {
            let path = temp_config_path();
            let store = MCPStore::setup_with_options(StoreOptions {
                config_path: Some(path.clone()),
                store: Some(JsonStoreConfig::memory()),
                namespace: Some(format!("shm-thousand-{}", uuid::Uuid::new_v4())),
                diagnostics: None,
                panel: PanelRole::ControlPanel,
            })
            .unwrap();
            let (target, shm_path) = shm_swap_target("thousand");

            let mut writers = Vec::new();
            for worker in 0..10 {
                let store = store.clone();
                writers.push(tokio::spawn(async move {
                    for index in 0..100 {
                        let key = format!("live-{}", worker * 100 + index);
                        store
                            .kv()
                            .put_entity("clients", &key, serde_json::json!({"index": key}))
                            .await
                            .unwrap();
                    }
                }));
            }
            let migration = store.swap_store(&target);
            let (result, ()) = tokio::join!(migration, async {
                for writer in writers {
                    writer.await.unwrap();
                }
            });
            let result = result.unwrap();
            assert!(result.online);

            for index in 0..1000 {
                let key = format!("live-{index}");
                assert!(
                    store
                        .kv()
                        .get_entity("clients", &key)
                        .await
                        .unwrap()
                        .is_some(),
                    "write '{key}' was lost across the migration"
                );
            }
            assert_eq!(result.target_store, "shm");
            assert_eq!(
                store
                    .kernel
                    .persistence
                    .store_config
                    .read()
                    .await
                    .store_name(),
                "shm"
            );
            std::fs::remove_dir_all(shm_path.parent().unwrap()).ok();
            std::fs::remove_file(path).ok();
        }

        #[tokio::test]
        async fn shm_tool_call_claim_elects_exactly_one_winner() {
            let path = temp_config_path();
            let store = MCPStore::setup_with_options(StoreOptions {
                config_path: Some(path.clone()),
                store: Some(JsonStoreConfig::memory()),
                namespace: Some(format!("shm-claim-{}", uuid::Uuid::new_v4())),
                diagnostics: None,
                panel: PanelRole::ControlPanel,
            })
            .unwrap();
            let (target, shm_path) = shm_swap_target("claim");
            let result = store.swap_store(&target).await.unwrap();

            // One remote tool-call request sitting in the shared store; every
            // panel that wakes up claims it. The claim is get_with_revision +
            // compare_and_delete, so concurrent claimers — within this process
            // or across panels — must elect exactly one winner (the primitive's
            // true cross-process race is covered by openkeyv shm_process CAS
            // tests; this pins the mcpstore claim_entity routing on shm).
            store
                .kv()
                .put_entity(
                    "tool_call_requests",
                    "req-1",
                    serde_json::json!({"request_id": "req-1"}),
                )
                .await
                .unwrap();
            let mut claimers = Vec::new();
            for _ in 0..16 {
                let store = store.clone();
                claimers.push(tokio::spawn(async move {
                    store
                        .kv()
                        .claim_entity("tool_call_requests", "req-1")
                        .await
                        .unwrap()
                }));
            }
            let mut winners = Vec::new();
            for claimer in claimers {
                if let Some(value) = claimer.await.unwrap() {
                    winners.push(value);
                }
            }
            assert_eq!(winners.len(), 1, "a request must have exactly one claimant");
            assert_eq!(winners[0]["request_id"], "req-1");
            // Rescans must not revive a claimed request.
            assert!(store
                .kv()
                .claim_entity("tool_call_requests", "req-1")
                .await
                .unwrap()
                .is_none());

            std::fs::remove_dir_all(shm_path.parent().unwrap()).ok();
            std::fs::remove_file(path).ok();
        }

        #[tokio::test]
        async fn swap_store_to_shm_reports_real_pause_and_replays() {
            let path = temp_config_path();
            let store = MCPStore::setup_with_options(StoreOptions {
                config_path: Some(path.clone()),
                store: Some(JsonStoreConfig::memory()),
                namespace: Some(format!("shm-pause-{}", uuid::Uuid::new_v4())),
                diagnostics: None,
                panel: PanelRole::ControlPanel,
            })
            .unwrap();
            let (target, shm_path) = shm_swap_target("pause");
            for index in 0..300 {
                store
                    .kv()
                    .put_entity(
                        "clients",
                        &format!("seed-{index}"),
                        serde_json::json!({"i": index}),
                    )
                    .await
                    .unwrap();
            }

            let writer_store = store.clone();
            let writer = async move {
                for index in 0..50 {
                    writer_store
                        .kv()
                        .put_entity(
                            "clients",
                            &format!("live-{index}"),
                            serde_json::json!({"i": index}),
                        )
                        .await
                        .unwrap();
                }
            };
            let (result, ()) = tokio::join!(store.swap_store(&target), writer);

            let result = result.unwrap();
            // The barrier replay actually drained live changes, verification
            // came from the read-back, and writers were only parked for the
            // drain — never for the bulk copy.
            assert!(result.online);
            assert!(result.replayed > 0, "expected the tail replay to run");
            assert!(
                result.pause_ms <= 100,
                "standard migration must pause writes at most 100ms, took {}ms",
                result.pause_ms
            );
            for index in 0..50 {
                assert!(
                    store
                        .kv()
                        .get_entity("clients", &format!("live-{index}"))
                        .await
                        .unwrap()
                        .is_some(),
                    "live write {index} lost"
                );
            }
            std::fs::remove_dir_all(shm_path.parent().unwrap()).ok();
            std::fs::remove_file(path).ok();
        }

        #[tokio::test]
        async fn swap_store_to_shm_normalizes_active_mode_to_open() {
            let path = temp_config_path();
            let store = MCPStore::setup_with_options(StoreOptions {
                config_path: Some(path.clone()),
                store: Some(JsonStoreConfig::memory()),
                namespace: Some(format!("shm-mode-{}", uuid::Uuid::new_v4())),
                diagnostics: None,
                panel: PanelRole::ControlPanel,
            })
            .unwrap();
            let (target, shm_path) = shm_swap_target("mode");
            store.swap_store(&target).await.unwrap();

            let stored = store.kernel.persistence.store_config.read().await;
            assert_eq!(stored.store_name(), "shm");
            assert_eq!(
                stored
                    .config
                    .get("mode")
                    .and_then(serde_json::Value::as_str),
                Some("open"),
                "the active shm config must be attach-only after cutover"
            );
            drop(stored);

            std::fs::remove_dir_all(shm_path.parent().unwrap()).ok();
            std::fs::remove_file(path).ok();
        }

        #[tokio::test]
        async fn event_log_snapshot_follows_cutover_generation() {
            let path = temp_config_path();
            let store = MCPStore::setup_with_options(StoreOptions {
                config_path: Some(path.clone()),
                store: Some(JsonStoreConfig::memory()),
                namespace: Some(format!("shm-epoch-{}", uuid::Uuid::new_v4())),
                diagnostics: None,
                panel: PanelRole::ControlPanel,
            })
            .unwrap();
            let (target, shm_path) = shm_swap_target("epoch");

            // A subscription resolved before the cutover must notice it through
            // the epoch watch instead of silently reading the dead store.
            let mut stale = store.event_log_snapshot().await.unwrap();
            assert_eq!(stale.generation, 0);
            store.swap_store(&target).await.unwrap();
            stale.changes.changed().await.unwrap();

            let fresh = store.event_log_snapshot().await.unwrap();
            assert_eq!(fresh.generation, 1);
            let collection =
                KvLayerManager::entity_collection_with_namespace(&store.namespace(), "clients");
            let mut subscription = fresh
                .log
                .subscribe(openkeyv::ChangeFeedRequest {
                    start: openkeyv::ChangeStart::Latest,
                    filter: openkeyv::ChangeFilter {
                        collections: vec![collection],
                        operations: vec![openkeyv::ChangeOperation::Put],
                    },
                })
                .await
                .unwrap();
            store
                .kv()
                .put_entity("clients", "post-swap", serde_json::json!({"v": 1}))
                .await
                .unwrap();
            let change = tokio::time::timeout(Duration::from_secs(5), subscription.recv())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(change.key, "post-swap");

            std::fs::remove_dir_all(shm_path.parent().unwrap()).ok();
            std::fs::remove_file(path).ok();
        }
    }
}
