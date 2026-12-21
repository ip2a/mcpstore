//! The read-only catalog `mcpstore fs` publishes a directory from, and the
//! request assertion that keeps every later call from that directory on the
//! mount it was published from.
//!
//! The catalog is derived through the projections the mount's own list
//! handlers serve — never from raw store state — so it equals what
//! `tools/list`, `resources/list`, `resources/templates/list` and
//! `prompts/list` return on this mount. A service that fails to list one
//! category degrades that category only: `degraded` carries (service,
//! category) pairs and the absent entries are that pair's entries alone —
//! not an error, and the service keeps its directory and every category it
//! does serve.

use std::collections::{hash_map, BTreeSet, HashMap};
use std::fmt;

use axum::extract::{Request, State};
use axum::http::{header::HeaderName, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use serde::{Deserialize, Serialize};

use super::catalog::{apply_service_routes, service_route_map, DiscoveryKind, DiscoveryPage};
use super::handler::scope_label;
use super::tools::{deserialize_items, read_required_string};
use super::*;

/// Path segment of the descriptor route on every mount: `POST {mount}/fs-catalog`.
pub(crate) const FS_CATALOG_ROUTE: &str = "fs-catalog";

/// Header naming the surface a request was prepared for. Absent on ordinary
/// MCP traffic; present on every request made from a published directory.
pub(crate) const FS_BINDING_HEADER: HeaderName = HeaderName::from_static("mcpstore-fs-binding");

/// URI scheme of the Skills extension: a listed resource under it is a skill
/// file, not an ordinary resource.
const SKILL_SCHEME: &str = "skill://";

/// The surface a published directory belongs to: the mount's scope and, on a
/// wired client mount, its client id.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct FsBinding {
    pub(crate) scope: ScopeRef,
    /// `None` on the generic mount, where the publisher writes `client_id: null`.
    pub(crate) client_id: Option<String>,
}

impl fmt::Display for FsBinding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} scope", scope_label(&self.scope))?;
        match &self.client_id {
            Some(client_id) => write!(f, " on client mount /mcp/{client_id}"),
            None => Ok(()),
        }
    }
}

/// What a published entry is. The declaration order is the catalog order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum FsKind {
    Tool,
    Resource,
    ResourceTemplate,
    Prompt,
    SkillFile,
}

/// One public entry of the mount.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct FsItem {
    pub(crate) kind: FsKind,
    /// Public key exactly as served: a tool or prompt name, a gateway URI.
    pub(crate) key: String,
    /// Public service names serving this entry, sorted and deduplicated;
    /// empty for a mount-wide helper.
    pub(crate) display_services: Vec<String>,
    /// What names the file: the key for a tool, the original URI or template
    /// for a resource, the original name for a prompt. Read before projection,
    /// never decoded back from a gateway URI.
    pub(crate) layout_key: String,
    /// The entry as its list handler serves it: a Tool, Resource,
    /// ResourceTemplate or Prompt.
    pub(crate) descriptor: Value,
}

/// Everything a directory is published from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct FsCatalog {
    pub(crate) binding: FsBinding,
    /// BLAKE3 of the canonical JSON of `binding`, `services` and `items`.
    pub(crate) digest: String,
    /// Public name of every service this mount shows, with or without
    /// entries; sorted.
    pub(crate) services: Vec<String>,
    /// Sorted by kind, then key.
    pub(crate) items: Vec<FsItem>,
    /// `(service, category)` pairs that could not be listed right now, sorted
    /// and deduplicated. Only the failed category's entries are absent from
    /// this catalog; the service keeps its directory and its other entries, a
    /// refresh after it recovers brings them back. Empty on a complete
    /// surface.
    #[serde(default)]
    pub(crate) degraded: Vec<(String, String)>,
}

/// Why a mount cannot describe its surface at all. A service that fails to
/// list is not this: the catalog degrades around it, naming it.
#[derive(Debug)]
pub(crate) enum FsCatalogError {
    /// The mount is narrowed to one instance or one business session.
    Narrowed,
    /// Listing this kind failed.
    Read { kind: &'static str, message: String },
}

impl FsCatalogError {
    fn read(kind: &'static str, error: impl fmt::Display) -> Self {
        Self::Read {
            kind,
            message: error.to_string(),
        }
    }
}

impl fmt::Display for FsCatalogError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Narrowed => write!(
                f,
                "this mount is narrowed to one instance or one business session; a directory is \
                 published from a whole scope"
            ),
            Self::Read { kind, message } => {
                write!(f, "listing {kind}s failed on this mount: {message}")
            }
        }
    }
}

impl IntoResponse for FsCatalogError {
    fn into_response(self) -> Response {
        let (status, code, details) = match &self {
            Self::Narrowed => (
                StatusCode::NOT_FOUND,
                "fs_catalog_narrowed",
                serde_json::json!({}),
            ),
            Self::Read { kind, .. } => (
                StatusCode::BAD_GATEWAY,
                "fs_catalog_read_failed",
                serde_json::json!({ "kind": kind }),
            ),
        };
        (
            status,
            Json(serde_json::json!({
                "error": { "code": code, "message": self.to_string(), "details": details }
            })),
        )
            .into_response()
    }
}

/// Canonical JSON: object keys sorted at every depth. Insertion order is
/// preserved by this crate's `serde_json`, so two reads of one catalog must
/// be brought to the same order before they can hash the same.
fn canonical_json(value: &Value, out: &mut Vec<u8>) -> serde_json::Result<()> {
    match value {
        Value::Object(fields) => {
            let mut fields: Vec<(&String, &Value)> = fields.iter().collect();
            fields.sort_unstable_by(|left, right| left.0.cmp(right.0));
            out.push(b'{');
            for (index, (key, field)) in fields.iter().enumerate() {
                if index > 0 {
                    out.push(b',');
                }
                serde_json::to_writer(&mut *out, key)?;
                out.push(b':');
                canonical_json(field, out)?;
            }
            out.push(b'}');
            Ok(())
        }
        Value::Array(items) => {
            out.push(b'[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(b',');
                }
                canonical_json(item, out)?;
            }
            out.push(b']');
            Ok(())
        }
        scalar => serde_json::to_writer(out, scalar),
    }
}

/// BLAKE3 of the canonical JSON of everything the catalog states. The
/// publisher replays it after reading resources: a catalog that moved
/// underneath is then refused, not published.
pub(crate) fn catalog_digest(
    binding: &FsBinding,
    services: &[String],
    items: &[FsItem],
) -> Result<String, serde_json::Error> {
    let mut document = Vec::new();
    canonical_json(
        &serde_json::json!({ "binding": binding, "services": services, "items": items }),
        &mut document,
    )?;
    Ok(blake3::hash(&document).to_hex().to_string())
}

/// `POST {mount}/fs-catalog`: everything the mount publishes.
pub(super) async fn fs_catalog_route(
    State(server): State<GatewayServer>,
) -> Result<Json<FsCatalog>, FsCatalogError> {
    Ok(Json(server.fs_catalog().await?))
}

/// Path of the descriptor route under a mount path.
pub(super) fn fs_catalog_path(mount: &str) -> String {
    format!("{mount}/{FS_CATALOG_ROUTE}")
}

/// Unpadded base64url of the `FsBinding` JSON: the value a published
/// directory asserts on every request it makes.
pub(crate) fn encode_fs_binding(binding: &FsBinding) -> Result<String, serde_json::Error> {
    Ok(URL_SAFE_NO_PAD.encode(serde_json::to_vec(binding)?))
}

fn decode_fs_binding(value: &str) -> Result<FsBinding, String> {
    let bytes = URL_SAFE_NO_PAD
        .decode(value)
        .map_err(|cause| format!("it is not unpadded base64url ({cause})"))?;
    serde_json::from_slice(&bytes)
        .map_err(|cause| format!("it is not an FsBinding document ({cause})"))
}

/// Outermost layer of every mount router. A request without the header is
/// ordinary MCP traffic. A request carrying it — every call from a published
/// directory — is served only when the binding is this mount's: a mount
/// re-pointed at another scope, or narrowed, fails the old directory's calls
/// instead of running them against the new surface.
pub(super) async fn fs_binding_guard(
    mount: Option<FsBinding>,
    request: Request,
    next: Next,
) -> Response {
    let asserted = {
        let mut values = request.headers().get_all(&FS_BINDING_HEADER).iter();
        match (values.next(), values.next()) {
            (None, _) => return next.run(request).await,
            (Some(_), Some(_)) => Err("it appears more than once".to_string()),
            (Some(value), None) => match value.to_str() {
                Err(_) => Err("it is not HTTP header text".to_string()),
                Ok(value) => decode_fs_binding(value),
            },
        }
    };
    match asserted {
        Ok(asserted) if mount.as_ref() == Some(&asserted) => next.run(request).await,
        Ok(asserted) => binding_refusal(
            StatusCode::PRECONDITION_FAILED,
            "fs_binding_mismatch",
            format!(
                "this request is bound to the {asserted}, but it is served by {}",
                serving(&mount)
            ),
            &mount,
        ),
        Err(cause) => binding_refusal(
            StatusCode::BAD_REQUEST,
            "fs_binding_invalid",
            format!("the {FS_BINDING_HEADER} header is invalid: {cause}"),
            &mount,
        ),
    }
}

fn serving(mount: &Option<FsBinding>) -> String {
    mount
        .as_ref()
        .map(|binding| format!("the {binding}"))
        .unwrap_or_else(|| "a view narrowed to one instance or one business session".to_string())
}

fn binding_refusal(
    status: StatusCode,
    code: &str,
    message: String,
    mount: &Option<FsBinding>,
) -> Response {
    (
        status,
        Json(serde_json::json!({
            "error": { "code": code, "message": message, "mount": mount }
        })),
    )
        .into_response()
}

/// One public key is one entry. Instances that list the same key are read
/// through the first of them, exactly as the read handlers resolve the key,
/// so that first listing keeps its descriptor and the others only add their
/// public service. The result is the catalog order: by kind, then key.
fn one_entry_per_key(items: Vec<FsItem>) -> Vec<FsItem> {
    let mut seen: HashMap<(FsKind, String), usize> = HashMap::with_capacity(items.len());
    let mut unique: Vec<FsItem> = Vec::with_capacity(items.len());
    for item in items {
        match seen.entry((item.kind, item.key.clone())) {
            hash_map::Entry::Occupied(first) => {
                unique[*first.get()]
                    .display_services
                    .extend(item.display_services);
            }
            hash_map::Entry::Vacant(first) => {
                first.insert(unique.len());
                unique.push(item);
            }
        }
    }
    for item in &mut unique {
        item.display_services.sort();
        item.display_services.dedup();
    }
    unique.sort_unstable_by(|left, right| (&left.kind, &left.key).cmp(&(&right.kind, &right.key)));
    unique
}

impl DiscoveryKind {
    /// The FS items of one complete page. Ownership and original keys are
    /// read before projection replaces the key with a gateway URI; the
    /// descriptor is the typed model the list handler puts on the wire.
    fn fs_items(self, page: DiscoveryPage) -> Result<Vec<FsItem>, ErrorData> {
        let malformed = |error: BoxErr| ErrorData::internal_error(error.to_string(), None);
        let mut originals = Vec::with_capacity(page.payloads.len());
        for payload in &page.payloads {
            originals.push((
                read_required_string(payload, "service_name").map_err(malformed)?,
                read_required_string(payload, self.key_field()).map_err(malformed)?,
            ));
        }
        let page = page.project()?;
        let public = match self {
            Self::Resources => typed(deserialize_items::<Resource>(page.payloads, self.label())?)?,
            Self::Templates => typed(deserialize_items::<ResourceTemplate>(
                page.payloads,
                self.label(),
            )?)?,
            Self::Prompts => typed(deserialize_items::<Prompt>(page.payloads, self.label())?)?,
        };
        let kind = |layout_key: &str| match self {
            DiscoveryKind::Resources if layout_key.starts_with(SKILL_SCHEME) => FsKind::SkillFile,
            DiscoveryKind::Resources => FsKind::Resource,
            DiscoveryKind::Templates => FsKind::ResourceTemplate,
            DiscoveryKind::Prompts => FsKind::Prompt,
        };
        originals
            .into_iter()
            .zip(public)
            .map(|((display_service, layout_key), descriptor)| {
                let key = descriptor[self.key_field()]
                    .as_str()
                    .filter(|key| !key.is_empty())
                    .map(str::to_string)
                    .ok_or_else(|| {
                        ErrorData::internal_error(
                            format!("projected {} carries no key", self.label()),
                            None,
                        )
                    })?;
                Ok(FsItem {
                    kind: kind(&layout_key),
                    key,
                    display_services: vec![display_service],
                    layout_key,
                    descriptor,
                })
            })
            .collect()
    }
}

fn typed<T: Serialize>(items: Vec<T>) -> Result<Vec<Value>, ErrorData> {
    items
        .into_iter()
        .map(|item| {
            serde_json::to_value(item)
                .map_err(|error| ErrorData::internal_error(error.to_string(), None))
        })
        .collect()
}

impl GatewayServer {
    /// The surface a published directory pins. `None` on a mount narrowed to
    /// one instance or one business session: that view is not a scope's.
    pub(crate) fn fs_binding(&self) -> Option<FsBinding> {
        (self.instance_id.is_none() && self.session_key.is_none()).then(|| FsBinding {
            scope: self.scope.clone(),
            client_id: self.caller.clone(),
        })
    }

    /// The whole public surface of this mount, read through the projections
    /// its list handlers serve. Reading publishes nothing: a search helper is
    /// in the catalog exactly when `tools/list` serves it now. A service that
    /// fails to list does not fail the catalog — the failed category is named
    /// in `degraded` and its entries of that category are absent; refresh
    /// brings them back once it recovers.
    pub(crate) async fn fs_catalog(&self) -> Result<FsCatalog, FsCatalogError> {
        let binding = self.fs_binding().ok_or(FsCatalogError::Narrowed)?;
        let routes = service_route_map(&self.store)
            .await
            .map_err(|error| FsCatalogError::read("service", error))?;
        let mut services = BTreeSet::new();
        let mut degraded = BTreeSet::new();
        let mut items = Vec::new();
        for discovery in DiscoveryKind::ALL {
            let page = discovery
                .read(self)
                .await
                .map_err(|error| FsCatalogError::read(discovery.label(), error))?;
            degraded.extend(
                page.skipped_services
                    .iter()
                    .cloned()
                    .map(|service| (service, discovery.label().to_owned())),
            );
            for item in discovery
                .fs_items(page)
                .map_err(|error| FsCatalogError::read(discovery.label(), error))?
            {
                services.extend(item.display_services.iter().cloned());
                items.push(item);
            }
        }

        let snapshot = self.catalog.ensure().await;
        for tool in &snapshot.tools {
            let display_services = snapshot
                .bindings
                .get(tool.name.as_ref())
                .map(ToolBinding::display_services)
                .unwrap_or_default();
            services.extend(display_services.iter().cloned());
            let key = tool.name.to_string();
            let descriptor =
                serde_json::to_value(tool).map_err(|error| FsCatalogError::read("tool", error))?;
            items.push(FsItem {
                kind: FsKind::Tool,
                key,
                display_services,
                layout_key: tool.name.to_string(),
                descriptor,
            });
        }

        // Every service of the scope is a directory, with or without entries.
        // The same routes decide its public name and whether it is shown; a
        // degraded category does not remove the service — only the entries of
        // that category are absent until it lists completely again.
        let identities: Vec<Value> = self
            .store
            .list_scope_instances(&self.scope)
            .await
            .map_err(|error| FsCatalogError::read("service", error))?
            .into_iter()
            .map(|instance| {
                serde_json::json!({
                    "instance_id": instance.instance_id,
                    "service_name": instance.service_name,
                })
            })
            .collect();
        for payload in apply_service_routes(identities, &routes)
            .map_err(|error| FsCatalogError::read("service", error))?
        {
            services.insert(
                payload["service_name"]
                    .as_str()
                    .map(str::to_string)
                    .ok_or_else(|| {
                        ErrorData::internal_error("service identity lost its name", None)
                    })
                    .map_err(|error| FsCatalogError::read("service", error))?,
            );
        }

        let degraded: Vec<(String, String)> = degraded.into_iter().collect();
        let services: Vec<String> = services.into_iter().collect();
        let items = one_entry_per_key(items);
        let digest = catalog_digest(&binding, &services, &items)
            .map_err(|error| FsCatalogError::read("catalog", error))?;
        Ok(FsCatalog {
            binding,
            digest,
            services,
            items,
            degraded,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{header, HeaderValue, Method};
    use mcpstore::{JsonStoreConfig, ServiceInstanceKey, StoreOptions};
    use tower::ServiceExt as _;

    fn encode(binding: &FsBinding) -> String {
        encode_fs_binding(binding).expect("binding serializes")
    }

    fn store_binding() -> FsBinding {
        FsBinding {
            scope: ScopeRef::Store,
            client_id: None,
        }
    }

    fn agent_binding(agent_id: &str) -> FsBinding {
        FsBinding {
            scope: ScopeRef::Agent {
                agent_id: agent_id.to_string(),
            },
            client_id: None,
        }
    }

    fn tool_item(name: &str, display_services: &[&str], description: &str) -> FsItem {
        FsItem {
            kind: FsKind::Tool,
            key: name.to_string(),
            display_services: display_services
                .iter()
                .map(|service| service.to_string())
                .collect(),
            layout_key: name.to_string(),
            descriptor: serde_json::json!({
                "name": name,
                "description": description,
                "inputSchema": { "type": "object", "properties": {} },
            }),
        }
    }

    /// A mount over an empty store, narrowed as asked.
    fn server(
        scope: ScopeRef,
        instance_id: Option<InstanceId>,
        session_key: Option<&str>,
        caller: Option<&str>,
    ) -> GatewayServer {
        let store = MCPStore::setup_with_options(StoreOptions {
            store: Some(JsonStoreConfig::memory()),
            ..StoreOptions::default()
        })
        .expect("memory store");
        let session_key = session_key.map(str::to_string);
        let catalog = GatewayCatalog::blank(
            Arc::clone(&store),
            scope.clone(),
            instance_id,
            session_key.clone(),
        );
        GatewayServer {
            scope_label: scope_label(&scope),
            store,
            scope,
            instance_id,
            session_key,
            catalog,
            management: Arc::new(GatewayManagementTools::default()),
            caller: caller.map(str::to_string),
            call_log: GatewayCallLog::new(),
            tool_call_budget: super::tools::GATEWAY_TOOL_CALL_BUDGET,
            routing_probe_delay_ms: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            in_flight: Arc::new(std::sync::Mutex::new(HashMap::new())),
            cancellation_generation: Arc::new(
                std::sync::atomic::AtomicU64::new(0),
            ),
        }
    }

    /// Put one exposed tool behind the given display services, as a catalog
    /// rebuild does: one list entry, one route per service.
    fn bind(server: &GatewayServer, tool_name: &str, display_services: &[&str]) -> Tool {
        let tool = Tool::new(
            tool_name.to_string(),
            format!("{tool_name} a caller."),
            Arc::new(Map::new()),
        );
        let candidates = display_services
            .iter()
            .map(|service| ToolRouteCandidate {
                instance_id: ServiceInstanceKey::new(*service, server.scope.clone()).instance_id(),
                tool_name: tool_name.to_string(),
                service_name: format!("audit-{service}"),
                display_service_name: service.to_string(),
                namespace_applied: false,
                name_mapped: false,
                weight: 0,
            })
            .collect();
        let catalog = server.catalog_handle();
        let mut snapshot = catalog.snapshot.write().unwrap();
        Arc::make_mut(&mut snapshot).bindings.insert(
            tool_name.to_string(),
            ToolBinding {
                tool: tool.clone(),
                candidates,
            },
        );
        Arc::make_mut(&mut snapshot).tools.push(tool.clone());
        drop(snapshot);
        tool
    }

    async fn send(router: axum::Router, request: Request<Body>) -> (StatusCode, Value) {
        let response = router.oneshot(request).await.expect("infallible");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .expect("bounded body");
        // A non-JSON body is kept as text, so a failed assertion shows it.
        let body = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
        (status, body)
    }

    async fn call(
        router: axum::Router,
        method: Method,
        uri: &str,
        binding: Option<&FsBinding>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, "127.0.0.1:1830")
            .header(header::ACCEPT, "application/json, text/event-stream");
        if let Some(binding) = binding {
            request = request.header(FS_BINDING_HEADER, encode(binding));
        }
        let body = match body {
            Some(json) => {
                request = request.header(header::CONTENT_TYPE, "application/json");
                Body::from(serde_json::to_vec(&json).expect("request body"))
            }
            None => Body::empty(),
        };
        send(router, request.body(body).expect("static request")).await
    }

    fn tools_list() -> Value {
        serde_json::json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" })
    }

    fn greet_call() -> Value {
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "greet", "arguments": { "name": "Bound" } },
        })
    }

    #[test]
    fn digest_is_canonical_and_covers_binding_services_and_items() {
        let items = vec![tool_item("greet", &["alpha", "beta"], "Greet caller.")];
        let services = vec!["alpha".to_string(), "beta".to_string()];
        let digest = catalog_digest(&store_binding(), &services, &items).unwrap();

        // The same statements with their keys built in another order.
        let reordered = FsItem {
            descriptor: serde_json::from_str(
                r#"{"inputSchema":{"properties":{},"type":"object"},"description":"Greet caller.","name":"greet"}"#,
            )
            .unwrap(),
            ..tool_item("greet", &["alpha", "beta"], "Greet caller.")
        };
        assert_eq!(
            catalog_digest(&store_binding(), &services, &[reordered]).unwrap(),
            digest
        );

        // A catalog read back from the wire replays to the digest it carries.
        let catalog = FsCatalog {
            binding: store_binding(),
            digest: digest.clone(),
            services: services.clone(),
            items: items.clone(),
            degraded: Vec::new(),
        };
        let wire: FsCatalog =
            serde_json::from_value(serde_json::to_value(&catalog).unwrap()).unwrap();
        assert_eq!(
            catalog_digest(&wire.binding, &wire.services, &wire.items).unwrap(),
            digest
        );

        // Binding, services and every descriptor field are all inside it.
        let client = FsBinding {
            scope: ScopeRef::Store,
            client_id: Some("claude".into()),
        };
        assert_ne!(catalog_digest(&client, &services, &items).unwrap(), digest);
        assert_ne!(
            catalog_digest(&store_binding(), &["alpha".to_string()], &items).unwrap(),
            digest
        );
        let renamed = vec![tool_item("greet", &["alpha", "beta"], "Greet a caller.")];
        assert_ne!(
            catalog_digest(&store_binding(), &services, &renamed).unwrap(),
            digest
        );
    }

    #[test]
    fn binding_header_decodes_only_its_own_document() {
        let binding = FsBinding {
            scope: ScopeRef::Agent {
                agent_id: "claude".into(),
            },
            client_id: Some("claude".into()),
        };
        assert_eq!(decode_fs_binding(&encode(&binding)).unwrap(), binding);

        let refusal =
            |value: &str| decode_fs_binding(value).expect_err("a binding header must be refused");
        assert!(refusal("not base64url!").contains("unpadded base64url"));
        // Padded, and symbols of the standard alphabet, are not the encoding.
        assert!(refusal(&format!("{}=", encode(&binding))).contains("unpadded base64url"));
        assert!(refusal("a+b/cde").contains("unpadded base64url"));
        // Bytes that decode are still refused unless they are an FsBinding.
        assert!(refusal(&URL_SAFE_NO_PAD.encode("hello")).contains("FsBinding document"));
        for document in [
            r#"{"type":"store"}"#,
            r#"{"scope":{"type":"all"},"client_id":null}"#,
            r#"{"scope":{"type":"agent"},"client_id":null}"#,
            r#"{"scope":{"type":"store"},"client_id":["claude"]}"#,
        ] {
            assert!(
                refusal(&URL_SAFE_NO_PAD.encode(document)).contains("FsBinding document"),
                "{document}"
            );
        }
        // A document that omits `client_id` names the generic mount, exactly
        // as `client_id: null` does.
        assert_eq!(
            decode_fs_binding(&URL_SAFE_NO_PAD.encode(r#"{"scope":{"type":"store"}}"#)).unwrap(),
            store_binding()
        );
    }

    #[test]
    fn one_public_key_is_one_entry() {
        // Two instances list the same public URI, in page order.
        let readme = |service: &str, description: &str| FsItem {
            kind: FsKind::Resource,
            key: "mcpstore://gateway/alpha__1/docs/readme".to_string(),
            display_services: vec![service.to_string()],
            layout_key: "docs://readme".to_string(),
            descriptor: serde_json::json!({ "uri": "docs://readme", "description": description }),
        };
        let manual = FsItem {
            key: "mcpstore://gateway/alpha__2/kit/manual".to_string(),
            layout_key: "kit://manual".to_string(),
            ..readme("alpha", "only listing")
        };

        let unique = one_entry_per_key(vec![
            readme("zeta", "first listing"),
            manual.clone(),
            readme("alpha", "second listing"),
        ]);

        // The first listing keeps its descriptor; the others add their service.
        assert_eq!(unique.len(), 2);
        assert_eq!(
            unique,
            vec![
                FsItem {
                    display_services: vec!["alpha".to_string(), "zeta".to_string()],
                    ..readme("zeta", "first listing")
                },
                manual,
            ]
        );
    }

    #[tokio::test]
    async fn catalog_serves_the_mount_surface_as_its_list_handlers_do() {
        let server = server(ScopeRef::Store, None, None, None);
        let tool = bind(&server, "greet", &["alpha", "beta"]);
        let router = streamable_http_router(server, "/mcp");

        let (status, catalog) =
            call(router.clone(), Method::POST, "/mcp/fs-catalog", None, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            catalog["binding"],
            serde_json::json!({ "scope": { "type": "store" }, "client_id": null })
        );
        // Public ownership only: the audit service names stay off the wire.
        assert_eq!(catalog["services"], serde_json::json!(["alpha", "beta"]));
        let items = catalog["items"].as_array().expect("items");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["kind"], "tool");
        assert_eq!(items[0]["key"], "greet");
        assert_eq!(items[0]["layout_key"], "greet");
        assert_eq!(
            items[0]["display_services"],
            serde_json::json!(["alpha", "beta"])
        );
        assert_eq!(items[0]["descriptor"], serde_json::to_value(&tool).unwrap());
        assert!(!catalog.to_string().contains("audit-"));

        // The same entry `tools/list` serves.
        let (status, listed) = call(
            router.clone(),
            Method::POST,
            "/mcp",
            None,
            Some(tools_list()),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{listed}");
        assert_eq!(
            listed["result"]["tools"],
            serde_json::json!([items[0]["descriptor"].clone()])
        );

        // Stable across reads, and replayable from the wire document.
        let (_, again) = call(router.clone(), Method::POST, "/mcp/fs-catalog", None, None).await;
        assert_eq!(again, catalog);
        let wire: FsCatalog = serde_json::from_value(catalog).unwrap();
        assert_eq!(
            catalog_digest(&wire.binding, &wire.services, &wire.items).unwrap(),
            wire.digest
        );

        let (status, _) = call(router, Method::GET, "/mcp/fs-catalog", None, None).await;
        assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    }

    #[tokio::test]
    async fn binding_header_must_name_the_serving_mount() {
        let server = server(ScopeRef::Store, None, None, None);
        bind(&server, "greet", &["alpha"]);
        let router = streamable_http_router(server, "/mcp");
        let store = store_binding();
        let other = agent_binding("claude");

        // Without the header this is ordinary MCP traffic; naming this mount
        // changes nothing.
        let (status, listed) = call(
            router.clone(),
            Method::POST,
            "/mcp",
            None,
            Some(tools_list()),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{listed}");
        let (status, _) = call(
            router.clone(),
            Method::POST,
            "/mcp/fs-catalog",
            Some(&store),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        // A directory of another scope never runs against this one — neither
        // its reads nor its calls.
        for (uri, body) in [("/mcp/fs-catalog", None), ("/mcp", Some(greet_call()))] {
            let (status, refused) =
                call(router.clone(), Method::POST, uri, Some(&other), body).await;
            assert_eq!(status, StatusCode::PRECONDITION_FAILED);
            assert_eq!(refused["error"]["code"], "fs_binding_mismatch");
            assert_eq!(
                refused["error"]["mount"],
                serde_json::json!({ "scope": { "type": "store" }, "client_id": null })
            );
            assert_eq!(
                refused["error"]["message"],
                "this request is bound to the agent:claude scope, but it is served by the store \
                 scope"
            );
        }

        // An unreadable assertion is refused before the request runs.
        let malformed = Request::builder()
            .method(Method::POST)
            .uri("/mcp")
            .header(FS_BINDING_HEADER, "%%%")
            .body(Body::empty())
            .expect("static request");
        let (status, refused) = send(router.clone(), malformed).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(refused["error"]["code"], "fs_binding_invalid");
        assert!(refused["error"]["message"]
            .as_str()
            .unwrap()
            .contains("the mcpstore-fs-binding header is invalid"));
        let duplicated = Request::builder()
            .method(Method::POST)
            .uri("/mcp")
            .header(FS_BINDING_HEADER, encode(&store))
            .header(FS_BINDING_HEADER, encode(&store))
            .body(Body::empty())
            .expect("static request");
        let (status, _) = send(router.clone(), duplicated).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let unreadable = Request::builder()
            .method(Method::POST)
            .uri("/mcp")
            .header(
                FS_BINDING_HEADER,
                HeaderValue::from_bytes(&[0xff]).expect("header value"),
            )
            .body(Body::empty())
            .expect("static request");
        let (status, _) = send(router, unreadable).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn narrowed_mounts_publish_no_catalog() {
        for server in [
            server(
                ScopeRef::Store,
                Some("11111111-1111-1111-1111-111111111111".parse().unwrap()),
                None,
                None,
            ),
            server(ScopeRef::Store, None, Some("session-1"), None),
        ] {
            let router = streamable_http_router(server, "/mcp");
            let (status, body) =
                call(router.clone(), Method::POST, "/mcp/fs-catalog", None, None).await;
            assert_eq!(status, StatusCode::NOT_FOUND);
            assert_eq!(body["error"]["code"], "fs_catalog_narrowed");

            // Nor may a directory of a whole scope run against this view.
            for (uri, request) in [("/mcp/fs-catalog", None), ("/mcp", Some(greet_call()))] {
                let (status, refused) = call(
                    router.clone(),
                    Method::POST,
                    uri,
                    Some(&store_binding()),
                    request,
                )
                .await;
                assert_eq!(status, StatusCode::PRECONDITION_FAILED);
                assert_eq!(refused["error"]["code"], "fs_binding_mismatch");
                assert_eq!(refused["error"]["mount"], Value::Null);
                assert_eq!(
                    refused["error"]["message"],
                    "this request is bound to the store scope, but it is served by a view \
                     narrowed to one instance or one business session"
                );
            }
        }
    }

    #[tokio::test]
    async fn client_mount_catalog_names_its_client() {
        let server = server(
            ScopeRef::Agent {
                agent_id: "claude".into(),
            },
            None,
            None,
            Some("claude"),
        );
        bind(&server, "greet", &["alpha"]);
        let router = streamable_http_router(server, "/mcp/claude");

        let (status, catalog) = call(
            router.clone(),
            Method::POST,
            "/mcp/claude/fs-catalog",
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            catalog["binding"],
            serde_json::json!({
                "scope": { "type": "agent", "agent_id": "claude" },
                "client_id": "claude",
            })
        );

        // The generic mount's URL is not this mount.
        let (status, _) = call(router.clone(), Method::POST, "/mcp/fs-catalog", None, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // A whole-store directory is another surface.
        let (status, refused) = call(
            router,
            Method::POST,
            "/mcp/claude/fs-catalog",
            Some(&store_binding()),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::PRECONDITION_FAILED);
        assert_eq!(
            refused["error"]["mount"],
            serde_json::json!({
                "scope": { "type": "agent", "agent_id": "claude" },
                "client_id": "claude",
            })
        );
    }
}
