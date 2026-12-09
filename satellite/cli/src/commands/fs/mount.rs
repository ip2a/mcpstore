//! The network edge of `mcpstore fs`: the gateway mount a directory is
//! published from. Every request but the first catalog read carries the
//! surface the directory asserts, so a mount re-pointed at another scope
//! refuses it instead of serving it. A credential is read from the
//! environment when a request is made and never stored.

use std::fmt;
use std::time::Duration;

use futures_util::StreamExt;
use reqwest::header::{HeaderValue, ACCEPT, CONTENT_TYPE};
use reqwest::StatusCode;
use serde_json::Value;
use url::Url;

use super::upstream::{resource_data, MAX_CATALOG_BYTES};
use crate::gateway::{
    catalog_digest, encode_fs_binding, FsBinding, FsCatalog, FS_BINDING_HEADER, FS_CATALOG_ROUTE,
};

/// Longest one request of a publication may take.
const READ_TIMEOUT: Duration = Duration::from_secs(120);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Room around a resource's base64 for the JSON envelope of `resources/read`.
const ENVELOPE_SLACK: usize = 64 * 1024;
/// Most of a refusal that is read to be reported.
const REFUSAL_LIMIT: usize = 64 * 1024;
/// Most of the answer to one tool call or prompt: upstream's per-body limit.
pub(crate) const CALL_LIMIT: usize = 16 * 1024 * 1024;

/// Why a publication could not read what it needs. Nothing is retried: the
/// condition is named and the caller decides.
#[derive(Debug)]
pub(crate) enum MountError {
    /// A non-2xx answer: the gateway's error envelope when it sent one.
    Refused {
        status: StatusCode,
        code: String,
        message: String,
    },
    /// A JSON-RPC error object.
    Rpc { code: i64, message: String },
    /// No answer before the deadline. A call may have been carried out.
    TimedOut,
    /// No answer, an answer over its limit, or one that is not what the
    /// mount promises.
    Transport(String),
}

impl fmt::Display for MountError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused {
                status,
                code,
                message,
            } => write!(
                f,
                "the mount refused the request ({code}, HTTP {}): {message}",
                status.as_u16()
            ),
            Self::Rpc { code, message } => {
                write!(f, "the mount returned an error ({code}): {message}")
            }
            Self::TimedOut => write!(
                f,
                "the mount did not answer within {} seconds; nothing was retried",
                READ_TIMEOUT.as_secs()
            ),
            Self::Transport(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for MountError {}

pub(crate) struct Mount {
    client: reqwest::Client,
    /// `origin` + mount path: the base of every request.
    url: String,
    /// The surface every request asserts; `None` until a catalog read named it.
    asserted: Option<FsBinding>,
    /// Environment variable a credential is read from at request time.
    token_env: Option<String>,
}

/// Split a mount URL into the origin that is trusted with a credential and
/// the mount path. Only an explicit HTTP(S) URL is accepted: no user
/// information, query or fragment, and HTTPS unless the host is this machine.
pub(crate) fn split_url(url: &str) -> Result<(String, String), String> {
    let parsed = Url::parse(url).map_err(|cause| format!("--mount {url} is not a URL: {cause}"))?;
    // What a refusal repeats: the host and the path, never a credential.
    let refused = |reason: &str| format!("--mount {} {reason}", shown(&parsed));
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(refused("must use http or https"));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(refused(
            "must not carry user information; name a variable with --token-env",
        ));
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(refused("must not carry a query or a fragment"));
    }
    if parsed.scheme() == "http" && !is_loopback(&parsed) {
        return Err(refused(
            "is not on this machine and must use https: a credential would be sent in clear",
        ));
    }
    let path = parsed.path().trim_end_matches('/');
    Ok((
        parsed.origin().ascii_serialization(),
        if path.is_empty() {
            "/".to_string()
        } else {
            path.to_string()
        },
    ))
}

/// The URL as a message may show it: its host and path, never what a user,
/// a password or a query could carry.
fn shown(url: &Url) -> String {
    format!("{}{}", url.origin().ascii_serialization(), url.path())
}

fn is_loopback(url: &Url) -> bool {
    match url.host_str() {
        Some("localhost") => true,
        Some(host) => host
            .trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback()),
        None => false,
    }
}

impl Mount {
    /// A client for a mount URL, asserting nothing yet.
    pub(crate) fn new(url: &str, token_env: Option<&str>) -> Result<Self, String> {
        let (origin, path) = split_url(url)?;
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(CONNECT_TIMEOUT)
            .build()
            .map_err(|cause| format!("building a client for {url}: {cause}"))?;
        Ok(Self {
            client,
            url: format!("{origin}{path}"),
            asserted: None,
            token_env: token_env.map(str::to_string),
        })
    }

    /// The surface every later request asserts.
    pub(crate) fn assert(&mut self, binding: &FsBinding) -> Result<(), serde_json::Error> {
        self.asserted = Some(binding.clone());
        Ok(())
    }

    fn assertion(&self) -> Result<Option<String>, serde_json::Error> {
        self.asserted.as_ref().map(encode_fs_binding).transpose()
    }

    /// The mount's whole public surface, checked against the digest it carries.
    pub(crate) async fn catalog(&self) -> Result<FsCatalog, MountError> {
        let result = self
            .post(
                &format!("{}/{FS_CATALOG_ROUTE}", self.url),
                None,
                MAX_CATALOG_BYTES,
            )
            .await?;
        let catalog: FsCatalog = serde_json::from_value(result).map_err(bad_answer)?;
        let digest = catalog_digest(&catalog.binding, &catalog.services, &catalog.items)
            .map_err(bad_answer)?;
        if digest != catalog.digest {
            return Err(MountError::Transport(
                "the catalog's digest does not match its content; this is not the answer of a \
                 mcpstore gateway"
                    .into(),
            ));
        }
        // The mount answers a mismatch with 412; this covers a proxy that
        // dropped the assertion on the way.
        if let Some(asserted) = &self.asserted {
            if asserted != &catalog.binding {
                return Err(MountError::Transport(format!(
                    "this mount serves the {}, not the {asserted} the directory asserts",
                    catalog.binding
                )));
            }
        }
        Ok(catalog)
    }

    /// The bytes of one concrete resource URI, at most `max_bytes` of them.
    pub(crate) async fn read_resource(
        &self,
        uri: &str,
        max_bytes: usize,
    ) -> Result<(Vec<u8>, Option<String>), MountError> {
        let limit = max_bytes.div_ceil(3) * 4 + ENVELOPE_SLACK;
        let mut result = self
            .rpc("resources/read", &[("uri", Some(&encoded(uri)?))], limit)
            .await?;
        typed(&mut result);
        let (bytes, mime) = resource_data(&result).map_err(bad_answer)?;
        if bytes.len() > max_bytes {
            return Err(MountError::Transport(format!(
                "resource {uri} is {} bytes, over the {max_bytes} byte limit of this directory; \
                 publish again with --max-resource-bytes",
                bytes.len()
            )));
        }
        Ok((bytes, mime))
    }

    /// One `tools/call` of a public tool, with its arguments as the bytes the
    /// entry decoded: the `result` of the answer, or the error the mount
    /// states.
    pub(crate) async fn call_tool(
        &self,
        name: &str,
        arguments: &[u8],
        limit: usize,
    ) -> Result<Value, MountError> {
        self.rpc(
            "tools/call",
            &[
                ("name", Some(&encoded(name)?)),
                ("arguments", Some(arguments)),
            ],
            limit,
        )
        .await
    }

    /// One `prompts/get` of a public prompt, with arguments when it was
    /// given any: the `result` of the answer, or the error the mount states.
    pub(crate) async fn get_prompt(
        &self,
        name: &str,
        arguments: Option<&[u8]>,
        limit: usize,
    ) -> Result<Value, MountError> {
        self.rpc(
            "prompts/get",
            &[("name", Some(&encoded(name)?)), ("arguments", arguments)],
            limit,
        )
        .await
    }

    /// One MCP request. `params` are the fields that are `Some`, each spliced
    /// in as the bytes given, so arguments reach the mount as they were read.
    /// The `result` of the answer, or the error the mount states.
    async fn rpc(
        &self,
        method: &str,
        params: &[(&str, Option<&[u8]>)],
        limit: usize,
    ) -> Result<Value, MountError> {
        let params = object(params)?;
        let body = object(&[
            ("jsonrpc", Some(b"\"2.0\"".as_slice())),
            ("id", Some(b"1".as_slice())),
            ("method", Some(&encoded(method)?)),
            ("params", Some(params.as_slice())),
        ])?;
        let answer = self.post(&self.url, Some(&body), limit).await?;
        match (answer.get("error"), answer.get("result")) {
            (Some(error), _) => Err(MountError::Rpc {
                code: error["code"].as_i64().unwrap_or_default(),
                message: text(error),
            }),
            (_, Some(result)) => Ok(result.clone()),
            (None, None) => Err(MountError::Transport(
                "the mount's answer carries neither a result nor an error".into(),
            )),
        }
    }

    /// One POST of JSON bytes to `url`, or none: the answer as JSON, whether
    /// it came plain or as the one event of a stream.
    async fn post(
        &self,
        url: &str,
        body: Option<&[u8]>,
        limit: usize,
    ) -> Result<Value, MountError> {
        let mut request = self
            .client
            .post(url)
            .header(ACCEPT, "application/json, text/event-stream")
            .timeout(READ_TIMEOUT);
        if let Some(assertion) = self.assertion().map_err(bad_answer)? {
            request = request.header(
                FS_BINDING_HEADER.clone(),
                HeaderValue::from_str(&assertion).map_err(bad_answer)?,
            );
        }
        if let Some(name) = &self.token_env {
            let token = std::env::var(name).map_err(|_| {
                MountError::Transport(format!(
                    "environment variable {name}, named by --token-env, is not set"
                ))
            })?;
            request = request.bearer_auth(token);
        }
        let request = match body {
            Some(body) => request
                .header(CONTENT_TYPE, "application/json")
                .body(body.to_vec()),
            None => request,
        };
        let response = request.send().await.map_err(transport)?;
        let status = response.status();
        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        let limit = if status.is_success() {
            limit
        } else {
            REFUSAL_LIMIT
        };
        let mut bytes = Vec::new();
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(transport)?;
            if bytes.len() + chunk.len() > limit {
                return Err(MountError::Transport(format!(
                    "the mount's answer is over the {limit} byte limit"
                )));
            }
            bytes.extend_from_slice(&chunk);
        }
        if !status.is_success() {
            return Err(refused(status, &bytes));
        }
        decode(&bytes, &content_type)
    }
}

/// A JSON object with the fields that are `Some`, each value spliced in as
/// the bytes given.
fn object(fields: &[(&str, Option<&[u8]>)]) -> Result<Vec<u8>, MountError> {
    let mut out = b"{".to_vec();
    for (name, value) in fields
        .iter()
        .filter_map(|&(name, value)| Some((name, value?)))
    {
        if out.len() > 1 {
            out.push(b',');
        }
        serde_json::to_writer(&mut out, name).map_err(bad_answer)?;
        out.extend_from_slice(b":");
        out.extend_from_slice(value);
    }
    out.push(b'}');
    Ok(out)
}

/// A text as the JSON string that carries it.
fn encoded(text: &str) -> Result<Vec<u8>, MountError> {
    serde_json::to_vec(text).map_err(bad_answer)
}

fn transport(error: reqwest::Error) -> MountError {
    // A connection that did not come about carried no request, so nothing ran;
    // any other timeout may have.
    if error.is_timeout() && !error.is_connect() {
        return MountError::TimedOut;
    }
    let mut message = format!("the mount could not be reached: {error}");
    if let Some(cause) = std::error::Error::source(&error) {
        message.push_str(&format!(" ({cause})"));
    }
    MountError::Transport(message)
}

fn refused(status: StatusCode, bytes: &[u8]) -> MountError {
    let envelope = serde_json::from_slice::<Value>(bytes).ok();
    match envelope
        .as_ref()
        .and_then(|body| body.get("error"))
        .filter(|error| error.is_object())
    {
        Some(error) => MountError::Refused {
            status,
            code: error
                .get("code")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_string(),
            message: text(error),
        },
        None => MountError::Refused {
            status,
            code: format!("http_{}", status.as_u16()),
            message: snippet(bytes),
        },
    }
}

/// An error object's message: its `message`, else its `data`, else itself.
fn text(error: &Value) -> String {
    error
        .get("message")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| error.get("data").map(Value::to_string))
        .unwrap_or_else(|| error.to_string())
}

/// A resource part says whether it is text or a blob only as a hint (MCP
/// `ResourceContents.type`); the upstream rules read the hint, so a part a
/// service sent without one is given the one its fields state.
fn typed(result: &mut Value) {
    let Some(parts) = result.get_mut("contents").and_then(Value::as_array_mut) else {
        return;
    };
    let Some([part]) = parts.first_chunk_mut() else {
        return;
    };
    let stated = ["text", "blob"]
        .into_iter()
        .find(|kind| part.get(kind).is_some_and(Value::is_string));
    if let (None, Some(kind)) = (part.get("type"), stated) {
        part["type"] = Value::String(kind.to_string());
    }
}

/// A stateless mount answers plain JSON; a session answers one SSE event.
fn decode(bytes: &[u8], content_type: &str) -> Result<Value, MountError> {
    if content_type.starts_with("text/event-stream") {
        let stream = std::str::from_utf8(bytes).map_err(|cause| bad_answer(cause))?;
        let mut data = String::new();
        for line in stream.lines() {
            if line.is_empty() {
                break;
            }
            if let Some(field) = line.strip_prefix("data:") {
                data.push_str(field.trim_start());
                data.push('\n');
            }
        }
        return serde_json::from_str(data.trim_end()).map_err(bad_answer);
    }
    serde_json::from_slice(bytes).map_err(bad_answer)
}

fn bad_answer(cause: impl fmt::Display) -> MountError {
    MountError::Transport(format!(
        "the mount's answer is not what it promises: {cause}"
    ))
}

fn snippet(bytes: &[u8]) -> String {
    let cut = bytes.len().min(200);
    String::from_utf8_lossy(&bytes[..cut]).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::header::AUTHORIZATION;
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::post;
    use axum::{Json, Router};
    use mcpstore::ScopeRef;
    use serde_json::json;

    use crate::gateway::{FsItem, FsKind};

    fn store_binding() -> FsBinding {
        FsBinding {
            scope: ScopeRef::Store,
            client_id: None,
        }
    }

    fn catalog(binding: FsBinding, description: &str) -> FsCatalog {
        let services = vec!["alpha".to_string()];
        let items = vec![FsItem {
            kind: FsKind::Tool,
            key: "greet".to_string(),
            display_services: services.clone(),
            layout_key: "greet".to_string(),
            descriptor: serde_json::json!({ "name": "greet", "description": description }),
        }];
        let digest = catalog_digest(&binding, &services, &items).unwrap();
        FsCatalog {
            binding,
            digest,
            services,
            items,
        }
    }

    #[test]
    fn a_mount_is_an_explicit_https_origin_and_a_path() {
        assert_eq!(
            split_url("http://127.0.0.1:1830/mcp").unwrap(),
            ("http://127.0.0.1:1830".to_string(), "/mcp".to_string())
        );
        assert_eq!(
            split_url("https://[::1]/mcp/research/").unwrap(),
            ("https://[::1]".to_string(), "/mcp/research".to_string())
        );
        assert_eq!(
            split_url("https://gateway.example.com").unwrap().0,
            "https://gateway.example.com"
        );
        assert!(split_url("http://localhost:1830/mcp").is_ok());

        for (url, refused) in [
            ("127.0.0.1:1830/mcp", "not a URL"),
            ("ftp://127.0.0.1/mcp", "http or https"),
            ("http://user:secret@127.0.0.1:1830/mcp", "user information"),
            (
                "http://127.0.0.1:1830/mcp?token=secret",
                "query or a fragment",
            ),
            ("http://127.0.0.1:1830/mcp#fragment", "query or a fragment"),
            ("http:///mcp", "must use https"),
            ("http://gateway.example.com/mcp", "must use https"),
        ] {
            let error = split_url(url).expect_err(url);
            assert!(error.contains(refused), "{url}: {error}");
            assert!(!error.contains("secret"), "{url}: {error}");
        }
    }

    /// A mount answering every shape the publisher reads: a catalog as JSON
    /// and as a stream, a resource behind a credential, the gateway's own
    /// refusals and a JSON-RPC error.
    async fn mount() -> String {
        let store = catalog(store_binding(), "Greet a caller.");
        let read = |headers: HeaderMap| async move {
            assert_eq!(
                headers
                    .get(AUTHORIZATION)
                    .and_then(|value| value.to_str().ok()),
                Some("Bearer secret-token")
            );
            assert_eq!(
                headers
                    .get(FS_BINDING_HEADER)
                    .and_then(|value| value.to_str().ok()),
                Some(encode_fs_binding(&store_binding()).unwrap().as_str())
            );
            Json(json!({
                "jsonrpc": "2.0", "id": 1,
                "result": { "contents": [{ "uri": "docs://readme", "text": "héllo" }] },
            }))
        };
        let refused = || async move {
            (
                StatusCode::PRECONDITION_FAILED,
                Json(json!({ "error": {
                    "code": "fs_binding_mismatch",
                    "message": "this request is bound to the store scope, but it is served by the agent scope",
                }})),
            )
        };
        let stream = catalog(
            FsBinding {
                scope: ScopeRef::Agent {
                    agent_id: "research".to_string(),
                },
                client_id: None,
            },
            "Greet a researcher.",
        );
        let stream = format!(
            "event: message\ndata: {}\n\n",
            serde_json::to_string(&stream).unwrap()
        );
        let app = Router::new()
            .route("/mcp/fs-catalog", post(move || std::future::ready(Json(store))))
            .route("/mcp", post(read))
            .route(
                "/errors/mcp",
                post(|| async move {
                    Json(json!({ "jsonrpc": "2.0", "id": 1, "error": {
                        "code": -32602, "message": "Unknown gateway resource URI",
                    }}))
                }),
            )
            .route("/refused/mcp/fs-catalog", post(refused))
            .route(
                "/partial/mcp/fs-catalog",
                post(|| async move {
                    (
                        StatusCode::CONFLICT,
                        Json(json!({ "error": {
                            "code": "fs_catalog_partial",
                            "message": "1 instance(s) in this scope failed to list resources, so the catalog is partial; connect or disable them, then publish again",
                            "details": { "kind": "resources", "skipped_instances": 1 },
                        }})),
                    )
                }),
            )
            .route(
                "/events/mcp/fs-catalog",
                post(move || async move {
                    ([(CONTENT_TYPE, "text/event-stream")], stream).into_response()
                }),
            )
            .route(
                "/empty/mcp/fs-catalog",
                post(|| async move { StatusCode::NO_CONTENT }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        url
    }

    #[tokio::test]
    async fn every_request_asserts_its_surface_and_carries_the_credential() {
        let url = mount().await;
        let token_env = "MCPSTORE_FS_TEST_TOKEN";
        let mut mount = Mount::new(&format!("{url}/mcp"), Some(token_env)).unwrap();

        // A named variable that is not set is an error, not a request without a credential.
        let error = mount.catalog().await.unwrap_err();
        assert!(error.to_string().contains(token_env), "{error}");

        std::env::set_var(token_env, "secret-token");
        // The catalog is read before the surface is known, so it asserts nothing.
        let catalog = mount.catalog().await.unwrap();
        assert_eq!(
            catalog.items[0].descriptor["description"],
            "Greet a caller."
        );

        mount.assert(&catalog.binding).unwrap();
        let (bytes, mime) = mount.read_resource("docs://readme", 1024).await.unwrap();
        assert_eq!(bytes, "héllo".as_bytes());
        assert_eq!(mime, None);

        // The limit is on the decoded bytes.
        let error = mount.read_resource("docs://readme", 5).await.unwrap_err();
        assert_eq!(
            error.to_string(),
            "resource docs://readme is 6 bytes, over the 5 byte limit of this directory; publish \
             again with --max-resource-bytes"
        );

        let mut other = Mount::new(&format!("{url}/refused/mcp"), None).unwrap();
        other.assert(&store_binding()).unwrap();
        let error = other.catalog().await.unwrap_err();
        assert_eq!(
            error.to_string(),
            "the mount refused the request (fs_binding_mismatch, HTTP 412): this request is \
             bound to the store scope, but it is served by the agent scope"
        );
        std::env::remove_var(token_env);
    }

    #[tokio::test]
    async fn streams_errors_and_empty_answers_are_told_apart() {
        let url = mount().await;
        let events = Mount::new(&format!("{url}/events/mcp"), None).unwrap();
        let catalog = events.catalog().await.unwrap();
        assert_eq!(
            catalog.items[0].descriptor["description"],
            "Greet a researcher."
        );

        // A JSON-RPC error is the mount's answer to the request itself.
        let mut errors = Mount::new(&format!("{url}/errors/mcp"), None).unwrap();
        errors.assert(&store_binding()).unwrap();
        assert_eq!(
            errors
                .read_resource("docs://readme", 1024)
                .await
                .unwrap_err()
                .to_string(),
            "the mount returned an error (-32602): Unknown gateway resource URI"
        );

        // A partial catalog is refused with the gateway's own code and message.
        let partial = Mount::new(&format!("{url}/partial/mcp"), None).unwrap();
        assert_eq!(
            partial.catalog().await.unwrap_err().to_string(),
            "the mount refused the request (fs_catalog_partial, HTTP 409): 1 instance(s) in this \
             scope failed to list resources, so the catalog is partial; connect or disable them, \
             then publish again"
        );

        let empty = Mount::new(&format!("{url}/empty/mcp"), None).unwrap();
        let error = empty.catalog().await.unwrap_err().to_string();
        assert!(
            error.contains("the mount's answer is not what it promises"),
            "{error}"
        );

        let unreachable = Mount::new("http://127.0.0.1:9/mcp", None).unwrap();
        assert!(unreachable
            .catalog()
            .await
            .unwrap_err()
            .to_string()
            .contains("could not be reached"));
    }
}
