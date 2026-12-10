use super::tools::{map_store_error, read_required_instance_id, read_required_string};
use super::*;

/// One native catalog kind a mount lists next to its tools. The list handlers
/// and the FS catalog read the same page through the same projection, so a
/// published directory describes exactly what MCP clients are served.
#[derive(Clone, Copy)]
pub(super) enum DiscoveryKind {
    Resources,
    Templates,
    Prompts,
}

/// A native catalog page of the mount's own view, routed but not yet
/// projected. Each payload still carries its original key (`uri`,
/// `uriTemplate`, `name`) next to the ownership a typed MCP model drops:
/// `instance_id` and the display `service_name`.
pub(super) struct DiscoveryPage {
    pub(super) kind: DiscoveryKind,
    pub(super) payloads: Vec<Value>,
    /// Public service names whose listing failed, routed like the entries
    /// themselves. Session and instance views fail instead of skipping.
    pub(super) skipped_services: Vec<String>,
}

impl DiscoveryKind {
    pub(super) const ALL: [Self; 3] = [Self::Resources, Self::Templates, Self::Prompts];

    /// Payload field carrying the key: the original before projection, the
    /// routed one after it.
    pub(super) fn key_field(self) -> &'static str {
        match self {
            Self::Resources => "uri",
            Self::Templates => "uriTemplate",
            Self::Prompts => "name",
        }
    }

    /// Name of the typed model in error messages.
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Resources => "resource",
            Self::Templates => "resource template",
            Self::Prompts => "prompt",
        }
    }

    /// The discovery column a complete page of this kind publishes to.
    pub(super) fn entry_kind(self) -> EntryKind {
        match self {
            Self::Resources => EntryKind::Resource,
            Self::Templates => EntryKind::ResourceTemplate,
            Self::Prompts => EntryKind::Prompt,
        }
    }

    /// Read the page through the mount's own view — business session, single
    /// instance or whole scope — and apply the service routes: a disabled
    /// service drops out, an overridden one carries its display name.
    pub(super) async fn read(self, server: &GatewayServer) -> Result<DiscoveryPage, ErrorData> {
        let store = &server.store;
        let (payloads, skipped_services) = if let Some(session_key) = server.session_key.as_deref()
        {
            let payloads = match self {
                Self::Resources => store.list_resources_in_session(session_key).await,
                Self::Templates => store.list_resource_templates_in_session(session_key).await,
                Self::Prompts => store.list_prompts_in_session(session_key).await,
            }
            .map_err(map_store_error)?;
            (payloads, Vec::new())
        } else if let Some(instance_id) = server.instance_id {
            let payloads = match self {
                Self::Resources => store.list_resources_for_instance(instance_id).await,
                Self::Templates => {
                    store
                        .list_resource_templates_for_instance(instance_id)
                        .await
                }
                Self::Prompts => store.list_prompts_for_instance(instance_id).await,
            }
            .map_err(map_store_error)?;
            (payloads, Vec::new())
        } else {
            let page = match self {
                Self::Resources => store.list_resources_scoped_page(&server.scope).await,
                Self::Templates => {
                    store
                        .list_resource_templates_scoped_page(&server.scope)
                        .await
                }
                Self::Prompts => store.list_prompts_scoped_page(&server.scope).await,
            }
            .map_err(map_store_error)?;
            (page.entries, page.skipped_services)
        };
        let routes = service_route_map(store).await.map_err(map_store_error)?;
        let payloads = apply_service_routes(payloads, &routes)?;
        // A skipped service keeps its configured public name: the routes map
        // by instance id, which a page that failed to list no longer holds.
        let skipped_services: Vec<String> = skipped_services
            .into_iter()
            .map(|service_name| serde_json::json!({ "service_name": service_name }))
            .filter_map(|payload| payload["service_name"].as_str().map(str::to_string))
            .collect();
        Ok(DiscoveryPage {
            kind: self,
            payloads,
            skipped_services,
        })
    }
}

impl DiscoveryPage {
    /// The public projection of this page, exactly what the list handler
    /// serves: gateway URIs for resources and templates, namespaced names for
    /// prompts that repeat an original name.
    pub(super) fn project(self) -> Result<Self, ErrorData> {
        let payloads = match self.kind {
            DiscoveryKind::Resources => project_catalog_uris(self.payloads, "uri", false)?,
            DiscoveryKind::Templates => project_catalog_uris(self.payloads, "uriTemplate", true)?,
            DiscoveryKind::Prompts => project_prompt_names(self.payloads)?,
        };
        Ok(Self { payloads, ..self })
    }
}

pub(super) fn project_prompt_names(mut payloads: Vec<Value>) -> Result<Vec<Value>, ErrorData> {
    let names = catalog_name_counts(&payloads, "name")
        .map_err(|error| ErrorData::internal_error(error.to_string(), None))?;
    for payload in &mut payloads {
        let original = read_required_string(payload, "name")
            .map_err(|error| ErrorData::internal_error(error.to_string(), None))?;
        if names.get(&original).copied().unwrap_or_default() < 2 {
            continue;
        }
        let service_name = read_required_string(payload, "service_name")
            .map_err(|error| ErrorData::internal_error(error.to_string(), None))?;
        let instance_id = read_required_instance_id(payload, "instance_id")
            .map_err(|error| ErrorData::internal_error(error.to_string(), None))?;
        payload
            .as_object_mut()
            .ok_or_else(|| ErrorData::internal_error("prompt must be an object", None))?
            .insert(
                "name".to_string(),
                Value::String(format!(
                    "{}__{}",
                    stable_namespace(&service_name, instance_id),
                    original
                )),
            );
    }
    Ok(payloads)
}

pub(super) fn resolve_projected_prompt(
    payloads: &[Value],
    projected_name: &str,
) -> Result<(InstanceId, String, String), ErrorData> {
    let names = catalog_name_counts(payloads, "name")
        .map_err(|error| ErrorData::internal_error(error.to_string(), None))?;
    for payload in payloads {
        let original = read_required_string(payload, "name")
            .map_err(|error| ErrorData::internal_error(error.to_string(), None))?;
        let instance_id = read_required_instance_id(payload, "instance_id")
            .map_err(|error| ErrorData::internal_error(error.to_string(), None))?;
        let service_name = read_required_string(payload, "service_name")
            .map_err(|error| ErrorData::internal_error(error.to_string(), None))?;
        let candidate = if names.get(&original).copied().unwrap_or_default() > 1 {
            format!(
                "{}__{}",
                stable_namespace(&service_name, instance_id),
                original
            )
        } else {
            original.clone()
        };
        if candidate == projected_name {
            return Ok((instance_id, original, service_name.to_string()));
        }
    }
    Err(ErrorData::invalid_params(
        format!("Unknown gateway prompt: {projected_name}"),
        None,
    ))
}

pub(super) fn catalog_name_counts(
    payloads: &[Value],
    field: &str,
) -> Result<HashMap<String, usize>, BoxErr> {
    let mut names = HashMap::new();
    for payload in payloads {
        *names
            .entry(read_required_string(payload, field)?)
            .or_default() += 1;
    }
    Ok(names)
}

pub(super) fn project_catalog_uris(
    mut payloads: Vec<Value>,
    field: &str,
    template: bool,
) -> Result<Vec<Value>, ErrorData> {
    for payload in &mut payloads {
        let projected = projected_catalog_uri(payload, field, template)
            .map_err(|error| ErrorData::internal_error(error.to_string(), None))?;
        let object = payload
            .as_object_mut()
            .ok_or_else(|| ErrorData::internal_error("catalog item must be an object", None))?;
        object.insert(field.to_string(), Value::String(projected));
    }
    Ok(payloads)
}

pub(super) fn resolve_projected_catalog_uri(
    payloads: &[Value],
    field: &str,
    template: bool,
    projected_uri: &str,
) -> Result<(InstanceId, String, String), ErrorData> {
    for payload in payloads {
        let candidate = projected_catalog_uri(payload, field, template)
            .map_err(|error| ErrorData::internal_error(error.to_string(), None))?;
        if candidate == projected_uri {
            return Ok((
                read_required_instance_id(payload, "instance_id")
                    .map_err(|error| ErrorData::internal_error(error.to_string(), None))?,
                read_required_string(payload, field)
                    .map_err(|error| ErrorData::internal_error(error.to_string(), None))?,
                read_required_string(payload, "service_name")
                    .map_err(|error| ErrorData::internal_error(error.to_string(), None))?,
            ));
        }
    }
    Err(ErrorData::invalid_params(
        format!("Unknown gateway resource URI: {projected_uri}"),
        None,
    ))
}

pub(super) fn projected_catalog_uri(
    payload: &Value,
    field: &str,
    template: bool,
) -> Result<String, BoxErr> {
    let original = read_required_string(payload, field)?;
    let service_name = read_required_string(payload, "service_name")?;
    let instance_id = read_required_instance_id(payload, "instance_id")?;
    let namespace = stable_namespace(&service_name, instance_id);
    let mut uri = url::Url::parse("mcpstore://gateway/")?;
    {
        let mut segments = uri
            .path_segments_mut()
            .map_err(|_| "gateway URI cannot contain path segments")?;
        segments.push(&namespace);
        if template {
            segments.push("template");
        }
        segments.push(&original);
    }
    Ok(uri.into())
}

/// A concrete URI that is an instance of a resource template the mount lists:
/// the instance that reads it, the template it declares, and the URI as that
/// instance must receive it.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct TemplateInstance {
    pub(super) instance_id: InstanceId,
    pub(super) uri_template: String,
    pub(super) uri: String,
    pub(super) service_name: String,
}

/// Resolve a URI that no listing names but that is an instance of a listed
/// template. In page order, the first payload whose projected template
/// matches wins — the rule `resolve_projected_catalog_uri` applies to listed
/// resources. `Ok(None)` when no template matches.
pub(super) fn resolve_template_instance(
    payloads: &[Value],
    projected_uri: &str,
) -> Result<Option<TemplateInstance>, ErrorData> {
    let internal = |error: BoxErr| ErrorData::internal_error(error.to_string(), None);
    for payload in payloads {
        let projected = projected_catalog_uri(payload, "uriTemplate", true).map_err(internal)?;
        let Some(captures) = match_template(&projected, projected_uri) else {
            continue;
        };
        let original = read_required_string(payload, "uriTemplate").map_err(internal)?;
        // A template matches only through simple expressions, so its own form
        // expands with the same captures; a failure here is a broken listing.
        let uri = expand_template(&original, &captures).ok_or_else(|| {
            ErrorData::internal_error(
                format!("resource template '{original}' does not expand"),
                None,
            )
        })?;
        return Ok(Some(TemplateInstance {
            instance_id: read_required_instance_id(payload, "instance_id").map_err(internal)?,
            uri_template: original,
            uri,
            service_name: read_required_string(payload, "service_name").map_err(internal)?,
        }));
    }
    Ok(None)
}

/// Captures of a projected template's variables in a URI, each as short as a
/// reader would split it; `None` when the URI is not an instance of it. Only
/// `{name}` and `{+name}` are matched: whatever else a server declares cannot
/// be expanded here and is not a readable instance.
pub(crate) fn match_template(projected: &str, uri: &str) -> Option<Vec<String>> {
    match_braces(projected, Braces::Encoded, uri)
}

fn match_braces(template: &str, braces: Braces, uri: &str) -> Option<Vec<String>> {
    // Matching is quadratic in the URI and in the number of expressions; no
    // resource URI or template comes near these bounds.
    const MAX_URI_BYTES: usize = 2048;
    const MAX_VARIABLES: usize = 16;

    if uri.len() > MAX_URI_BYTES {
        return None;
    }
    let parts = parse_template(template, braces)?;
    if parts
        .iter()
        .filter(|part| matches!(part, Part::Variable { .. }))
        .count()
        > MAX_VARIABLES
    {
        return None;
    }
    match_parts(&parts, uri)
}

/// The public URI the mount serves for a concrete URI named in a listed
/// template's original form; `None` when the template does not match. The
/// mount splits the public URI the same way, so it resolves the instance this
/// returns the URI of to the template `original` names.
pub(crate) fn project_template_instance(
    original: &str,
    projected: &str,
    uri: &str,
) -> Option<String> {
    let captures = match_braces(original, Braces::Raw, uri)?;
    let public = expand_braces(projected, Braces::Encoded, &captures)?;
    (match_braces(projected, Braces::Encoded, &public) == Some(captures)).then_some(public)
}

/// Fill an instance's own template with captures taken from its projection.
pub(super) fn expand_template(original: &str, captures: &[String]) -> Option<String> {
    expand_braces(original, Braces::Raw, captures)
}

fn expand_braces(template: &str, braces: Braces, captures: &[String]) -> Option<String> {
    let parts = parse_template(template, braces)?;
    let mut captures = captures.iter();
    let mut uri = String::with_capacity(template.len());
    for part in &parts {
        match part {
            Part::Literal(literal) => uri.push_str(literal),
            Part::Variable { .. } => uri.push_str(captures.next()?),
        }
    }
    captures.next().is_none().then_some(uri)
}

#[derive(Debug, PartialEq, Eq)]
enum Part {
    Literal(String),
    /// `{name}`; reserved marks `{+name}`.
    Variable {
        reserved: bool,
    },
}

/// Which braces a template is written with. An instance's own template uses
/// `{` and `}`; its projection encodes them as `%7B` and `%7D`.
#[derive(Clone, Copy)]
enum Braces {
    Raw,
    Encoded,
}

fn parse_template(template: &str, braces: Braces) -> Option<Vec<Part>> {
    let token = match braces {
        Braces::Raw => 1,
        Braces::Encoded => 3,
    };
    let mut parts = Vec::new();
    let mut rest = template;
    while let Some(open) = brace(rest, braces, true) {
        let after = open + token;
        let close = brace(&rest[after..], braces, false)? + after;
        let literal = &rest[..open];
        if !literal.is_empty() {
            parts.push(Part::Literal(literal.to_owned()));
        }
        let expression = match braces {
            Braces::Raw => rest[after..close].to_owned(),
            Braces::Encoded => percent_decode(&rest[after..close])?,
        };
        let name = expression.strip_prefix('+').unwrap_or(&expression);
        if !is_varname(name) {
            return None;
        }
        parts.push(Part::Variable {
            reserved: name.len() != expression.len(),
        });
        rest = &rest[close + token..];
    }
    if !rest.is_empty() {
        parts.push(Part::Literal(rest.to_owned()));
    }
    Some(parts)
}

/// Byte offset of the next brace, opening or closing, as `braces` writes it.
fn brace(text: &str, braces: Braces, opening: bool) -> Option<usize> {
    let (open, close) = match braces {
        Braces::Raw => (b"{".as_slice(), b"}".as_slice()),
        Braces::Encoded => (b"%7B".as_slice(), b"%7D".as_slice()),
    };
    let wanted = if opening { open } else { close };
    text.as_bytes()
        .windows(wanted.len())
        .position(|window| window.eq_ignore_ascii_case(wanted))
}

/// Percent-decode as the projection encoded: every `%XX` is one byte.
fn percent_decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let high = (*bytes.get(index + 1)? as char).to_digit(16)?;
            let low = (*bytes.get(index + 2)? as char).to_digit(16)?;
            out.push((high * 16 + low) as u8);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// RFC 6570 `varname`: dot-separated words of ASCII letters, digits, `_` and
/// percent-encoded bytes. Nothing else is a variable this gateway expands.
fn is_varname(name: &str) -> bool {
    name.split('.').all(|word| {
        let bytes = word.as_bytes();
        let mut index = 0;
        while let Some(byte) = bytes.get(index) {
            match byte {
                byte if byte.is_ascii_alphanumeric() || *byte == b'_' => index += 1,
                b'%' if bytes
                    .get(index + 1..index + 3)
                    .is_some_and(|hex| hex.iter().all(u8::is_ascii_hexdigit)) =>
                {
                    index += 3
                }
                _ => return false,
            }
        }
        !bytes.is_empty()
    })
}

/// Offer the lengths a variable can take, shortest first, until `visit`
/// accepts one. A simple value is unreserved characters and percent-encoded
/// bytes; a reserved one is anything.
fn variable_ends(rest: &str, reserved: bool, mut visit: impl FnMut(usize) -> bool) {
    let mut end = 0;
    while end < rest.len() {
        if visit(end) {
            return;
        }
        let step = if reserved {
            rest[end..].chars().next().map_or(0, char::len_utf8)
        } else {
            simple_unit(&rest.as_bytes()[end..])
        };
        if step == 0 {
            return;
        }
        end += step;
    }
    visit(end);
}

/// Length of the next unreserved character or percent-encoded byte; zero
/// when the value would contain anything else.
fn simple_unit(bytes: &[u8]) -> usize {
    match bytes.first() {
        Some(byte) if byte.is_ascii_alphanumeric() || b"_-.~".contains(byte) => 1,
        Some(b'%')
            if bytes
                .get(1..3)
                .is_some_and(|hex| hex.iter().all(u8::is_ascii_hexdigit)) =>
        {
            3
        }
        _ => 0,
    }
}

/// `match_parts` in two passes over one table: `reachable[part][position]`
/// says `uri[position..]` matches `parts[part..]`. The table is what keeps
/// an ambiguous template from being searched twice, or exponentially.
fn match_parts(parts: &[Part], uri: &str) -> Option<Vec<String>> {
    let length = uri.len();
    let mut reachable = vec![vec![false; length + 1]; parts.len() + 1];
    reachable[parts.len()][length] = true;
    for part in (0..parts.len()).rev() {
        for position in (0..=length).rev() {
            if !uri.is_char_boundary(position) {
                continue;
            }
            let rest = &uri[position..];
            reachable[part][position] = match &parts[part] {
                Part::Literal(literal) => rest
                    .strip_prefix(literal.as_str())
                    .is_some_and(|_| reachable[part + 1][position + literal.len()]),
                Part::Variable { reserved } => {
                    let mut hits = false;
                    variable_ends(rest, *reserved, |end| {
                        hits = reachable[part + 1][position + end];
                        hits
                    });
                    hits
                }
            };
        }
    }
    if !reachable[0][0] {
        return None;
    }
    // Walk the shortest reading: every variable takes the least text that
    // still lets the rest match.
    let mut captures = Vec::new();
    let (mut part, mut position) = (0, 0);
    while part < parts.len() {
        match &parts[part] {
            Part::Literal(literal) => position += literal.len(),
            Part::Variable { reserved } => {
                let rest = &uri[position..];
                let mut end = None;
                variable_ends(rest, *reserved, |candidate| {
                    end = Some(candidate);
                    reachable[part + 1][position + candidate]
                });
                let end = end.expect("reachable");
                captures.push(rest[..end].to_owned());
                position += end;
            }
        }
        part += 1;
    }
    Some(captures)
}

/// Effective service routes indexed by instance, shared by every catalog
/// projection/call path so names round-trip. Corrupt stored rules are warned
/// and skipped — one bad row must not take down the whole catalog.
pub(super) async fn service_route_map(
    store: &MCPStore,
) -> Result<HashMap<InstanceId, mcpstore::ServiceRouteRule>, mcpstore::Error> {
    Ok(store
        .list_service_routes_lenient()
        .await?
        .into_iter()
        .map(|rule| (rule.instance_id, rule))
        .collect())
}

/// Project the raw catalog payloads through per-instance service routes:
/// disabled services drop out entirely, overridden services expose their
/// display name in place of the real one (tool prefixes, namespaces, and
/// reverse resolution all see the projected name). Call identically on the
/// projection and resolution paths so names round-trip.
///
/// The real service name is preserved under `real_service_name` for
/// observability surfaces (call log) that must stay joinable with the
/// services page.
pub(super) fn apply_service_routes(
    payloads: Vec<Value>,
    routes: &HashMap<InstanceId, mcpstore::ServiceRouteRule>,
) -> Result<Vec<Value>, ErrorData> {
    payloads
        .into_iter()
        .map(|mut payload| {
            let instance_id = read_required_instance_id(&payload, "instance_id")
                .map_err(|error| ErrorData::internal_error(error.to_string(), None))?;
            match routes.get(&instance_id) {
                Some(rule) if !rule.common.enabled.unwrap_or(true) => Ok(None),
                Some(rule) if rule.common.display_name.is_some() => {
                    if let Some(object) = payload.as_object_mut() {
                        object.insert(
                            "service_name".to_string(),
                            Value::String(rule.common.display_name.clone().expect("checked above")),
                        );
                        object.insert(
                            "real_service_name".to_string(),
                            Value::String(rule.service_name.clone()),
                        );
                    }
                    Ok(Some(payload))
                }
                _ => Ok(Some(payload)),
            }
        })
        .collect::<Result<Vec<Option<Value>>, ErrorData>>()
        .map(|payloads| payloads.into_iter().flatten().collect())
}

/// Effective tool routes indexed by (instance, raw tool name). Lenient on
/// corrupt rows for the same reason as the service map.
pub(super) async fn tool_route_map(
    store: &MCPStore,
) -> Result<HashMap<(InstanceId, String), mcpstore::ToolRouteRule>, mcpstore::Error> {
    Ok(store
        .list_tool_routes_lenient()
        .await?
        .into_iter()
        .map(|rule| ((rule.instance_id.clone(), rule.tool_name.clone()), rule))
        .collect())
}

/// Project tool payloads through tool routes: display_name replaces the
/// exposed name (canonical raw name stays in `tool_name`), description/icons/
/// weight ride along. `enabled=false` **hides** the tool from the gateway
/// (same as prompts/services) — filtered out of the returned vec.
pub(super) fn apply_tool_routes(
    payloads: Vec<Value>,
    routes: &HashMap<(InstanceId, String), mcpstore::ToolRouteRule>,
) -> Vec<Value> {
    let mut out = Vec::with_capacity(payloads.len());
    for mut payload in payloads {
        let Some(instance_id) = read_required_instance_id(&payload, "instance_id").ok() else {
            out.push(payload);
            continue;
        };
        let lookup_name = payload
            .get("tool_name")
            .and_then(Value::as_str)
            .or_else(|| payload.get("name").and_then(Value::as_str))
            .map(str::to_string);
        let Some(name) = lookup_name else {
            out.push(payload);
            continue;
        };
        let Some(rule) = routes.get(&(instance_id, name)) else {
            out.push(payload);
            continue;
        };
        if !rule.common.enabled.unwrap_or(true) {
            continue;
        }
        if let Some(object) = payload.as_object_mut() {
            if let Some(display) = rule
                .common
                .display_name
                .as_ref()
                .filter(|name| !name.trim().is_empty())
            {
                object.insert("name".to_string(), Value::String(display.clone()));
            }
            if let Some(description) = rule.common.description.as_ref() {
                object.insert(
                    "description".to_string(),
                    Value::String(description.clone()),
                );
            }
            if let Some(icons) = rule.common.icons.as_ref() {
                object.insert("icons".to_string(), icons.clone());
            }
            object.insert(
                "weight".to_string(),
                Value::Number(rule.common.weight.into()),
            );
        }
        out.push(payload);
    }
    out
}

pub(super) fn service_namespace(service_name: &str) -> String {
    service_name
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '_' || character == '-' {
                character
            } else {
                '-'
            }
        })
        .collect()
}

/// Truncate a tool name to at most `max_len` bytes without splitting a UTF-8
/// character, so multi-byte names never come out mangled.
pub(super) fn truncate_tool_name(name: &str, max_len: usize) -> String {
    if name.len() <= max_len {
        return name.to_string();
    }
    let mut end = max_len;
    while end > 0 && !name.is_char_boundary(end) {
        end -= 1;
    }
    name[..end].to_string()
}

pub(super) fn stable_namespace(service_name: &str, instance_id: InstanceId) -> String {
    format!("{}__{instance_id}", service_namespace(service_name))
}

/// Cap tool names at this many bytes for hub projection.
pub(super) const MAX_TOOL_NAME: usize = 64;

/// Legacy namespaced tool name helper (kept for unit tests / reference).
/// Live gateway projection now allows same exposed names and routes by
/// override `weight` instead of auto-suffixing collisions.
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn exposed_tool_name(
    service_name: &str,
    original_name: &str,
    taken: &mut HashMap<String, usize>,
) -> String {
    let base = format!("{}__{original_name}", service_namespace(service_name));
    let base_truncated = truncate_tool_name(&base, MAX_TOOL_NAME);
    let count = taken.entry(base_truncated.clone()).or_insert(0);
    *count += 1;
    if *count == 1 {
        base_truncated
    } else {
        let suffix = format!("_{count}");
        let budget = MAX_TOOL_NAME.saturating_sub(suffix.len());
        format!("{}{suffix}", truncate_tool_name(&base, budget))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mcpstore::RouteFields;

    fn payload() -> Value {
        serde_json::json!({
            "name": "write_file",
            "tool_name": "write_file",
            "instance_id": "11111111-1111-1111-1111-111111111111",
            "service_name": "filesystem",
            "input_schema": {"type": "object"},
        })
    }

    fn rule(instance: &str, tool: &str, common: RouteFields) -> mcpstore::ToolRouteRule {
        mcpstore::ToolRouteRule {
            instance_id: instance.parse().unwrap(),
            service_name: "filesystem".into(),
            scope: ScopeRef::Store,
            tool_name: tool.into(),
            common,
            arguments: Vec::new(),
            safety_policy: None,
            updated_at: 0,
            version: 1,
        }
    }

    #[test]
    fn enabled_display_name_replaces_exposed_name() {
        let payloads = vec![payload()];
        let mut map = HashMap::new();
        map.insert(
            (
                "11111111-1111-1111-1111-111111111111".parse().unwrap(),
                "write_file".to_string(),
            ),
            rule("11111111-1111-1111-1111-111111111111", "write_file", {
                let mut common = RouteFields::default();
                common.display_name = Some("safe_write".into());
                common.description = Some("renamed".into());
                common.weight = 3;
                common
            }),
        );
        let payloads = apply_tool_routes(payloads, &map);
        assert_eq!(payloads[0]["name"], "safe_write");
        assert_eq!(payloads[0]["tool_name"], "write_file");
        assert_eq!(payloads[0]["description"], "renamed");
        assert_eq!(payloads[0]["weight"], 3);
    }

    #[test]
    fn template_instances_match_the_shortest_reading_of_a_projection() {
        // One instance's template, as its listing carries it.
        let payload = serde_json::json!({
            "uriTemplate": "news://articles/{id}/body/{+part}~x",
            "instance_id": "11111111-1111-1111-1111-111111111111",
            "service_name": "news",
        });
        let projected = projected_catalog_uri(&payload, "uriTemplate", true).unwrap();
        assert_eq!(
            projected,
            "mcpstore://gateway/news__11111111-1111-1111-1111-111111111111/template/\
             news:%2F%2Farticles%2F%7Bid%7D%2Fbody%2F%7B+part%7D~x"
        );
        let uri = format!(
            "mcpstore://gateway/news__11111111-1111-1111-1111-111111111111/template/\
             news:%2F%2Farticles%2Fa1%2Fbody%2Fdeep%2Ffile%2520x~x"
        );
        let captures = match_template(&projected, &uri).unwrap();
        assert_eq!(captures, ["a1", "deep%2Ffile%2520x"]);
        assert_eq!(
            resolve_template_instance(&[payload.clone()], &uri)
                .unwrap()
                .unwrap()
                .uri,
            "news://articles/a1/body/deep%2Ffile%2520x~x"
        );

        // A literal the projection encoded matches only in its encoded form.
        let payload = serde_json::json!({
            "uriTemplate": "news://a b/{q}?x=1",
            "instance_id": "11111111-1111-1111-1111-111111111111",
            "service_name": "news",
        });
        let projected = projected_catalog_uri(&payload, "uriTemplate", true).unwrap();
        assert!(projected.ends_with("template/news:%2F%2Fa%20b%2F%7Bq%7D%3Fx=1"));
        let uri = projected.replace("%7Bq%7D", "v%3D2");
        assert_eq!(
            resolve_template_instance(&[payload], &uri)
                .unwrap()
                .unwrap()
                .uri,
            "news://a b/v%3D2?x=1"
        );
    }

    #[test]
    fn template_instances_resolve_to_the_listing_that_matches() {
        let (first, second) = (
            "11111111-1111-1111-1111-111111111111",
            "33333333-3333-3333-3333-333333333333",
        );
        let template = |template: &str, service: &str, instance: &str| {
            serde_json::json!({
                "uriTemplate": template,
                "instance_id": instance,
                "service_name": service,
            })
        };
        let payloads = vec![
            template("db://{table}/{row}", "db", first),
            template(
                "db://{+rest}",
                "wide",
                "22222222-2222-2222-2222-222222222222",
            ),
        ];
        let uri = format!(
            "mcpstore://gateway/db__{first}/template/db:%2F%2Fusers%2F{}",
            "7"
        );
        assert_eq!(
            resolve_template_instance(&payloads, &uri).unwrap(),
            Some(TemplateInstance {
                instance_id: first.parse().unwrap(),
                uri_template: "db://{table}/{row}".to_string(),
                uri: "db://users/7".to_string(),
                service_name: "db".to_string(),
            })
        );

        // The same template under another instance resolves to that instance.
        let mut listings = payloads.clone();
        listings.push(template("db://{table}/{row}", "db", second));
        let there = format!(
            "mcpstore://gateway/db__{second}/template/db:%2F%2Fusers%2F{}",
            "7"
        );
        let instance = resolve_template_instance(&listings, &there)
            .unwrap()
            .unwrap();
        assert_eq!(instance.instance_id, second.parse().unwrap());
        assert_eq!(instance.uri, "db://users/7");
        // A namespace no listing has, or no template at all.
        assert!(
            resolve_template_instance(&listings, &uri.replace("db__1111", "db__9999"))
                .unwrap()
                .is_none()
        );
        assert!(
            resolve_template_instance(&listings, "mcpstore://gateway/x/template/y")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn template_instances_take_the_shortest_reading() {
        // Both variables share one stretch of text: `a` stops at the first
        // `b`, `b` gives up everything the trailing `c` needs.
        let uri = format!("{}abcbxc", encode("t/"));
        let captures = match_template(&encode("t/{a}b{b}c"), &uri).unwrap();
        assert_eq!(captures, ["a", "cbx"]);
        assert_eq!(
            expand_template("t/{a}b{b}c", &captures).unwrap(),
            "t/abcbxc"
        );
        // A reading no left-to-right greedy match finds: `b` is read past the
        // first `bc` it meets, up to the one the URI ends with.
        let uri = format!("{}babcbcbc", encode("t/"));
        let captures = match_template(&encode("t/{a}b{b}bc"), &uri).unwrap();
        assert_eq!(captures, ["", "abcbc"]);
        assert_eq!(
            expand_template("t/{a}b{b}bc", &captures).unwrap(),
            "t/babcbcbc"
        );
        // Adjacent variables: the first takes nothing, the last the rest.
        assert_eq!(
            match_template(&encode("t/{x}{y}"), &format!("{}abc", encode("t/"))).unwrap(),
            ["", "abc"]
        );
        // An empty value is a value.
        assert_eq!(
            match_template(&encode("t/{x}/end"), &format!("{}%2Fend", encode("t/"))).unwrap(),
            [""]
        );
        // Values are taken as they arrive, percent-encoding included.
        assert_eq!(
            match_template(&encode("t/{x}"), &format!("{}%E5%90%8D", encode("t/"))).unwrap(),
            ["%E5%90%8D"]
        );
    }

    #[test]
    fn template_instances_refuse_what_they_cannot_expand() {
        // Operators, modifiers, lists, defaults and malformed names.
        for template in [
            "t/{/path}",
            "t/{#x}",
            "t/{.x}",
            "t/{x,y}",
            "t/{x:3}",
            "t/{x*}",
            "t/{x=1}",
            "t/{.}",
            "t/{x..y}",
            "t/{ x }",
            "t/{x",
            "t/}x{",
        ] {
            assert!(
                match_template(&encode(template), &format!("{}v", encode("t/"))).is_none(),
                "{template}"
            );
        }
        // The name is read as the projection decoded it, so a percent-encoded
        // name is the same name in both forms, and one outside the grammar is
        // refused in both.
        let uri = format!("{}v", encode("t/"));
        assert_eq!(
            expand_template(
                "t/{a%20b}",
                &match_template(&encode("t/{a%20b}"), &uri).unwrap()
            )
            .unwrap(),
            "t/v"
        );
        assert!(encode("t/{名}").contains("%7B%E5%90%8D%7D"));
        assert!(match_template(&encode("t/{名}"), &uri).is_none());
        // A simple value is unreserved or percent-encoded: `%2F` is one of
        // its bytes, a raw `:` ends it.
        let template = encode("t/{x}/end");
        let value =
            |value: &str| match_template(&template, &format!("{}{value}%2Fend", encode("t/")));
        assert_eq!(value("a%2Fb").unwrap(), ["a%2Fb"]);
        assert!(value("a:b").is_none());
        // Not an instance: another literal, nothing at all.
        assert!(match_template(&template, &format!("{}a%2Fend%2Fagain", encode("t/"))).is_none());
        assert!(match_template(&encode("t/{x}"), "").is_none());
        // Beyond the bounds of the search: one URI byte over, one variable over.
        // An original URI becomes the public URI the mount resolves to the
        // same instance; a URI no expression covers matches nothing.
        let template = encode("t/{x}/end");
        assert_eq!(
            project_template_instance("t/{x}/end", &template, "t/a%20b/end"),
            Some(format!("{}a%20b%2Fend", encode("t/")))
        );
        assert_eq!(
            project_template_instance("t/{x}/end", &template, "t/a/b/end"),
            None
        );
        let reserved = encode("t/{+x}/end");
        assert_eq!(
            project_template_instance("t/{+x}/end", &reserved, "t/a/b/end"),
            Some(format!("{}a/b%2Fend", encode("t/")))
        );
        let padded = format!("{}{}", encode("t/"), "a".repeat(2048 - encode("t/").len()));
        assert!(match_template(&encode("t/{x}"), &padded).is_some());
        assert!(match_template(&encode("t/{x}"), &format!("{padded}a")).is_none());
        let sixteen = format!("t/{{{}}}", "v}{v".repeat(15));
        assert!(match_template(
            &encode(&sixteen),
            &format!("{}{}", encode("t/"), "a".repeat(16))
        )
        .is_some());
        let seventeen = format!("t/{{{}}}", "v}{v".repeat(16));
        assert!(match_template(
            &encode(&seventeen),
            &format!("{}{}", encode("t/"), "a".repeat(17))
        )
        .is_none());
    }

    /// A template as its projection writes it.
    fn encode(template: &str) -> String {
        projected_catalog_uri(
            &serde_json::json!({
                "uriTemplate": template,
                "instance_id": "11111111-1111-1111-1111-111111111111",
                "service_name": "svc",
            }),
            "uriTemplate",
            true,
        )
        .unwrap()
    }

    #[test]
    fn disabled_override_hides_tool() {
        let payloads = vec![payload()];
        let mut map = HashMap::new();
        map.insert(
            (
                "11111111-1111-1111-1111-111111111111".parse().unwrap(),
                "write_file".to_string(),
            ),
            rule("11111111-1111-1111-1111-111111111111", "write_file", {
                let mut common = RouteFields::default();
                common.display_name = Some("safe_write".into());
                common.enabled = Some(false);
                common
            }),
        );
        let payloads = apply_tool_routes(payloads, &map);
        assert!(payloads.is_empty());
    }
}
