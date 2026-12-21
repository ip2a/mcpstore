//! Test-only fixtures shared across transport and store tests. Compiled
//! nowhere outside `cfg(test)`; every consumer is in-crate.

use std::sync::Arc;

/// Raw streamable-HTTP MCP fixture: answers `server/discover` with a
/// configurable JSON-RPC error (or an id-mismatched response for the
/// uncorrelated case) and `initialize` either properly or with -32601.
/// One request per connection (`Connection: close`); counts the probes it
/// served so tests can assert exactly-one fallback.
pub(crate) struct RawHandshakeServer {
    pub discover_reply: DiscoverReply,
    pub reject_initialize: bool,
    pub discover_count: Arc<std::sync::atomic::AtomicUsize>,
    pub initialize_count: Arc<std::sync::atomic::AtomicUsize>,
}

#[derive(Clone)]
pub(crate) enum DiscoverReply {
    RpcError(i32),
    MismatchedId,
}

impl RawHandshakeServer {
    pub(crate) async fn spawn(self) -> String {
        use tokio::io::AsyncReadExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let discover_reply = self.discover_reply;
        let reject_initialize = self.reject_initialize;
        let discover_count = self.discover_count;
        let initialize_count = self.initialize_count;
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let discover_reply = discover_reply.clone();
                let discover_count = discover_count.clone();
                let initialize_count = initialize_count.clone();
                tokio::spawn(async move {
                    let mut head = Vec::new();
                    let mut buffer = vec![0u8; 16 * 1024];
                    // Read headers.
                    let head_end = loop {
                        let n = match socket.read(&mut buffer).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => n,
                        };
                        head.extend_from_slice(&buffer[..n]);
                        if let Some(i) = head.windows(4).position(|w| w == b"\r\n\r\n") {
                            break i + 4;
                        }
                    };
                    let head_text = String::from_utf8_lossy(&head[..head_end]).to_string();
                    let content_length = head_text
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().ok())?
                        })
                        .unwrap_or(0);
                    let mut body = head[head_end..].to_vec();
                    while body.len() < content_length {
                        let n = match socket.read(&mut buffer).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => n,
                        };
                        body.extend_from_slice(&buffer[..n]);
                    }
                    serve_request(
                        &mut socket,
                        &head_text,
                        &body,
                        &discover_reply,
                        reject_initialize,
                        &discover_count,
                        &initialize_count,
                    )
                    .await;
                });
            }
        });
        format!("http://{addr}/mcp")
    }
}

async fn serve_request(
    socket: &mut tokio::net::TcpStream,
    head: &str,
    body: &[u8],
    discover_reply: &DiscoverReply,
    reject_initialize: bool,
    discover_count: &std::sync::atomic::AtomicUsize,
    initialize_count: &std::sync::atomic::AtomicUsize,
) {
    use std::sync::atomic::Ordering;
    use tokio::io::AsyncWriteExt;
    let is_get = head.starts_with("GET ");
    async fn write(socket: &mut tokio::net::TcpStream, response: String) {
        let _ = socket.write_all(response.as_bytes()).await;
    }
    if is_get {
        write(
            socket,
            "HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_string(),
        )
        .await;
        return;
    }
    let request: serde_json::Value = match serde_json::from_slice(body) {
        Ok(value) => value,
        Err(_) => return,
    };
    let id = request.get("id").cloned();
    let rpc_method = request.get("method").and_then(|m| m.as_str()).unwrap_or("");
    let payload: serde_json::Value = match rpc_method {
        "server/discover" => {
            discover_count.fetch_add(1, Ordering::SeqCst);
            match discover_reply {
                DiscoverReply::RpcError(code) => serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {"code": code, "message": "discover rejected", "data": null},
                }),
                DiscoverReply::MismatchedId => serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": "mismatched-session-id",
                    "result": {"status": "ok"},
                }),
            }
        }
        "initialize" => {
            initialize_count.fetch_add(1, Ordering::SeqCst);
            if reject_initialize {
                serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {"code": -32601, "message": "method not found: initialize", "data": null},
                })
            } else {
                serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": "2025-06-18",
                        "capabilities": {},
                        "serverInfo": {"name": "raw-fixture", "version": "1.0"},
                    },
                })
            }
        }
        _ if id.is_some() => serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": -32601, "message": "method not found", "data": null},
        }),
        // Notifications (e.g. notifications/initialized) get an empty 202.
        _ => serde_json::Value::Null,
    };
    if payload.is_null() {
        write(
            socket,
            "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
        )
        .await;
        return;
    }
    let body = payload.to_string();
    write(
        socket,
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        ),
    )
    .await;
}
