use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

use serde_json::{json, Map, Value};

use super::{content_hash, invalid, io_message, parse_document, require_url};
use crate::agents::manifest_setup::{DocumentSection, Scope};
use crate::agents::ClientSetup;
use crate::{Error, FailureCode, Result};

/// Entry-table key names the host scans for on top of declared locators.
/// Clients keep aggregating per-project tables under these few keys, so the
/// manifest never has to describe them; scan rows are always read-only.
const WELL_KNOWN_TABLES: [&str; 4] = ["mcpServers", "mcp_servers", "mcp", "servers"];

/// Read all native MCP definitions declared for this client in the selected local workspace.
pub fn read_document_in_workspace(
    client_id: &str,
    url: &str,
    workspace: Option<&Path>,
) -> Result<Value> {
    let registry = crate::agents::all();
    let setup = registry
        .iter()
        .find(|setup| setup.id() == client_id)
        .ok_or_else(|| invalid(format!("Unknown client plugin: {client_id}")))?;
    require_url(url)?;
    let reports = enumerate(&registry, Some(client_id), workspace)?;
    let report = &reports[client_id];
    if let Some((code, message)) = &report.primary_error {
        if !report.read_any {
            return Err(Error::new(*code, message.clone()));
        }
    }
    let document = setup
        .primary_document_index()
        .and_then(|index| setup.document_sections().get(index));
    Ok(json!({
        "has_documents": !setup.document_sections().is_empty(),
        "path": report.primary_path,
        "format": document.map(|doc| &doc.format),
        "servers_key": document.map(|_| setup.servers_key()),
        "entries": report.entries,
        "revision": report.revision,
        "url": url,
        "recommended": setup.entry_value(url).ok(),
        "items": report.items,
        "sections": super::sources::declared_sections(setup.as_ref(), workspace)?,
        "diagnostics": report.diagnostics,
    }))
}

/// Summaries for the enabled registry. Inventory never publishes the entry values.
pub fn client_inventory_documents(
    registry: &[std::sync::Arc<dyn ClientSetup>],
    workspace: Option<&Path>,
) -> Result<Value> {
    let reports = enumerate(registry, None, workspace)?;
    let mut clients = Map::new();
    for (id, report) in reports {
        let servers = report.read_any.then(|| {
            report
                .items
                .iter()
                .map(|item| &item["name"])
                .collect::<Vec<_>>()
        });
        clients.insert(
            id.to_owned(),
            json!({
                "mcp_servers": servers,
                "config_path": report.primary_path.or(report.first_path).unwrap_or_default(),
                "config_exists": report.exists,
                "unsupported_fields": report.unsupported_fields,
                "diagnostics": report.diagnostics,
                "items": report.items,
            }),
        );
    }
    Ok(Value::Object(clients))
}

#[derive(Default)]
struct Report {
    entries: Map<String, Value>,
    items: Vec<Value>,
    item_indexes: HashMap<String, usize>,
    diagnostics: Vec<String>,
    unsupported_fields: Vec<String>,
    primary_path: Option<String>,
    first_path: Option<String>,
    primary_error: Option<(FailureCode, String)>,
    revision: String,
    exists: bool,
    read_any: bool,
}

struct Source<'a> {
    setup: &'a dyn ClientSetup,
    document: &'a DocumentSection,
    primary: bool,
    path: PathBuf,
    identity: PathBuf,
    revision: String,
}

/// Where an entry-level mutation should land. The host owns editability and
/// resolves the locator address that produced the selected entry.
pub(super) struct EntryMutationTarget {
    pub path: PathBuf,
    pub address: Vec<String>,
    pub format: String,
    pub create_container: bool,
    pub create_file: bool,
}

/// An absolute, explicitly chosen directory fixes the boundary for workspace-relative sources.
pub(super) fn workspace_root(path: &Path) -> Result<PathBuf> {
    if !path.is_absolute() || !path.is_dir() {
        return Err(invalid(
            "workspace must be an existing absolute local directory",
        ));
    }
    fs::canonicalize(path).map_err(|e| invalid(io_message(path, &e)))
}

fn workspace_path(root: &Path, relative: &str) -> Result<PathBuf> {
    let path = Path::new(relative);
    if relative.is_empty()
        || relative.starts_with('~')
        || !path
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
    {
        return Err(invalid(
            "workspace_file must be a relative path inside the selected workspace",
        ));
    }
    let mut resolved = root.to_owned();
    for component in path.components() {
        resolved.push(component);
        match fs::canonicalize(&resolved) {
            Ok(path) if path.starts_with(root) => resolved = path,
            Ok(_) => return Err(invalid("workspace_file escapes the selected workspace")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(invalid(io_message(&resolved, &e))),
        }
    }
    Ok(resolved)
}

fn resolve_path(document: &DocumentSection, workspace: Option<&Path>) -> Result<Option<PathBuf>> {
    if let Some(relative) = &document.workspace_file {
        let root = workspace.ok_or_else(|| invalid("requires a selected workspace"))?;
        return workspace_path(root, relative).map(Some);
    }
    let paths = crate::agents::expand_tilde(document.platform_candidates());
    Ok(paths
        .iter()
        .find(|path| path.is_file())
        .or_else(|| paths.first())
        .cloned())
}

struct Snapshot {
    bytes: Vec<u8>,
    revision: String,
    parsed: HashMap<String, Result<Value>>,
}

/// Walk the already-canonical address using directory handles. If a project swaps
/// a component for a symlink after resolution, the open fails at that component.
#[cfg(unix)]
fn open_source(path: &Path) -> io::Result<fs::File> {
    use rustix::fs::{open, openat, Mode, OFlags};
    let directory = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut fd = open("/", directory, Mode::empty())?;
    let mut parts = path
        .strip_prefix("/")
        .map_err(io::Error::other)?
        .components()
        .peekable();
    while let Some(part) = parts.next() {
        let flags = if parts.peek().is_some() {
            directory
        } else {
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC
        };
        fd = openat(fd, part.as_os_str(), flags, Mode::empty())?;
    }
    Ok(fs::File::from(fd))
}

#[cfg(not(unix))]
fn open_source(path: &Path) -> io::Result<fs::File> {
    fs::File::open(path)
}

fn open_snapshot(path: &Path) -> Result<Snapshot> {
    let access_error = |error: io::Error| invalid(io_message(path, &error));
    let mut file = open_source(path).map_err(access_error)?;
    if !file.metadata().map_err(access_error)?.is_file() {
        return Err(invalid(format!("{} is not a regular file", path.display())));
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(access_error)?;
    let revision = if bytes.is_empty() {
        String::new()
    } else {
        content_hash(&bytes)
    };
    Ok(Snapshot {
        bytes,
        revision,
        parsed: HashMap::new(),
    })
}

fn enumerate(
    registry: &[std::sync::Arc<dyn ClientSetup>],
    client: Option<&str>,
    workspace: Option<&Path>,
) -> Result<BTreeMap<&'static str, Report>> {
    let workspace = workspace.map(workspace_root).transpose()?;
    let mut reports = BTreeMap::new();
    let mut sources = Vec::new();
    for setup in registry.iter() {
        let report = reports.entry(setup.id()).or_insert_with(Report::default);
        for (index, document) in setup.document_sections().iter().enumerate() {
            let primary =
                setup.primary_document_index() == Some(index) && document.workspace_file.is_none();
            let result = resolve_path(document, workspace.as_deref());
            let path = match result {
                Ok(Some(path)) => path,
                Ok(None) => continue,
                Err(error) => {
                    report.diagnostics.push(format!(
                        "document {}: {}",
                        document.id,
                        error.message()
                    ));
                    continue;
                }
            };
            if primary {
                report.primary_path = Some(path.display().to_string());
            }
            report
                .first_path
                .get_or_insert_with(|| path.display().to_string());
            match fs::symlink_metadata(&path) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => {
                    report.error(document, primary, &invalid(io_message(&path, &e)));
                    continue;
                }
                Ok(meta) if primary && !meta.is_file() => {
                    report.error(
                        document,
                        true,
                        &invalid(format!("{} is not a regular file", path.display())),
                    );
                    continue;
                }
                _ => {}
            }
            let identity = match fs::canonicalize(&path) {
                Ok(path) => path,
                Err(e) => {
                    report.error(document, primary, &invalid(io_message(&path, &e)));
                    continue;
                }
            };
            if document.workspace_file.is_some()
                && !workspace
                    .as_ref()
                    .is_some_and(|root| identity.starts_with(root))
            {
                report.error(
                    document,
                    primary,
                    &invalid("workspace_file escapes the selected workspace"),
                );
                continue;
            }
            report.exists = true;
            sources.push(Source {
                setup: setup.as_ref(),
                document,
                primary,
                path,
                identity,
                revision: String::new(),
            });
        }
    }

    let wanted: HashSet<PathBuf> = sources
        .iter()
        .filter(|s| client.is_none_or(|id| s.setup.id() == id))
        .map(|s| s.identity.clone())
        .collect();
    let mut snapshots = HashMap::new();
    let mut readers = HashMap::<String, BTreeSet<&str>>::new();
    for source in &mut sources {
        if !wanted.contains(&source.identity) {
            continue;
        }
        let report = reports
            .get_mut(source.setup.id())
            .expect("registered client");
        let snapshot = snapshots
            .entry(source.identity.clone())
            .or_insert_with(|| open_snapshot(&source.identity));
        let snapshot = match snapshot {
            Ok(snapshot) => snapshot,
            Err(error) => {
                report.error(source.document, source.primary, error);
                continue;
            }
        };
        source.revision.clone_from(&snapshot.revision);
        if source.primary {
            report.revision.clone_from(&snapshot.revision);
        }
        if snapshot.bytes.is_empty() {
            report.read_any |= source.document.format == "toml";
            continue;
        }
        let parsed = snapshot
            .parsed
            .entry(source.document.format.clone())
            .or_insert_with(|| {
                parse_document(
                    &source.document.format,
                    &source.document.format,
                    &snapshot.bytes,
                )
            });
        let parsed = match parsed {
            Ok(parsed) => parsed,
            Err(error) => {
                report.error(source.document, source.primary, error);
                continue;
            }
        };
        if source.primary {
            report.unsupported_fields = super::super::unsupported_fields(
                source.setup.servers_key(),
                source.setup.supported_fields(),
                parsed,
            );
        }
        for locator in &source.document.locators {
            let detail = client == Some(source.setup.id());
            let project = match locator.scope {
                Scope::User | Scope::ProjectLocal => None,
                Scope::ProjectShared => {
                    workspace.as_deref().and_then(Path::to_str).map(str::to_owned)
                }
            };
            let kind = RowKind {
                scope: match locator.scope {
                    Scope::User => "user",
                    Scope::ProjectShared => "project_shared",
                    // Manifests cannot declare project_local (host scan only).
                    Scope::ProjectLocal => continue,
                },
                project,
                writable: true,
                origin: "declared",
            };
            let mut state = TableReader {
                source,
                workspace: workspace.as_deref(),
                report,
                readers: &mut readers,
                detail,
            };
            state.visit(parsed, &locator.table, &mut Vec::new(), kind);
        }
        // Well-known-table scan over the same snapshot: undeclared nested
        // tables (Claude's `projects.*.mcpServers` shape) surface read-only.
        let mut state = TableReader {
            source,
            workspace: workspace.as_deref(),
            report,
            readers: &mut readers,
            detail: client == Some(source.setup.id()),
        };
        state.scan(parsed, &mut Vec::new());
    }
    for report in reports.values_mut() {
        for item in &mut report.items {
            item["readers"] = json!(readers.get(item["id"].as_str().expect("entry id")));
        }
    }
    Ok(reports)
}

impl Report {
    fn error(&mut self, document: &DocumentSection, primary: bool, error: &Error) {
        self.diagnostics
            .push(format!("document {}: {}", document.id, error.message()));
        if primary {
            self.primary_error = Some((error.code(), error.message().to_owned()));
        }
    }
}

/// How a reported entry row was produced: a declared locator (potentially
/// writable) or the host's well-known-table scan (always read-only).
struct RowKind {
    scope: &'static str,
    project: Option<String>,
    writable: bool,
    origin: &'static str,
}

struct TableReader<'a, 's> {
    source: &'a Source<'s>,
    workspace: Option<&'a Path>,
    report: &'a mut Report,
    readers: &'a mut HashMap<String, BTreeSet<&'static str>>,
    detail: bool,
}

impl TableReader<'_, '_> {
    /// Walk a declared locator's literal key path down to its entry table.
    fn visit(&mut self, node: &Value, segments: &[String], address: &mut Vec<String>, kind: RowKind) {
        match segments.split_first() {
            None => match node.as_object() {
                None => self.invalid_table(),
                Some(map) => {
                    self.report.read_any = true;
                    for (name, value) in map {
                        self.entry(address, name, value, &kind);
                    }
                }
            },
            Some((key, rest)) => match node.get(key) {
                Some(next) => {
                    address.push(key.clone());
                    self.visit(next, rest, address, kind);
                    address.pop();
                }
                None if node.is_object() => self.report.read_any = true,
                None => self.invalid_table(),
            },
        }
    }

    /// Scan a parsed document for well-known entry tables the manifest did
    /// not declare. A root-level table reports as user scope (or the
    /// workspace scope for workspace files); a table nested under a member
    /// key reports as project-local bound to that key, shown only when the
    /// selected workspace matches. Scan rows never write.
    fn scan(&mut self, node: &Value, address: &mut Vec<String>) {
        let Some(map) = node.as_object() else {
            return;
        };
        let shared_workspace = self
            .workspace
            .and_then(Path::to_str)
            .filter(|_| self.source.document.workspace_file.is_some());
        for (key, value) in map {
            if WELL_KNOWN_TABLES.contains(&key.as_str()) {
                if let Some(members) = value.as_object() {
                    // The table key belongs to the address so scan rows share
                    // ids with a declared locator over the same table.
                    address.push(key.clone());
                    match address.len() {
                        1 => {
                            let kind = match shared_workspace {
                                Some(project) => RowKind {
                                    scope: "project_shared",
                                    project: Some(project.to_owned()),
                                    writable: false,
                                    origin: "scan",
                                },
                                None => RowKind {
                                    scope: "user",
                                    project: None,
                                    writable: false,
                                    origin: "scan",
                                },
                            };
                            self.report.read_any = true;
                            for (name, entry_value) in members {
                                self.entry(address, name, entry_value, &kind);
                            }
                        }
                        _ => {
                            let parent = address[address.len() - 2].clone();
                            let selected = self
                                .workspace
                                .is_some_and(|root| same_project(root, &parent));
                            if selected {
                                let kind = RowKind {
                                    scope: "project_local",
                                    project: Some(parent),
                                    writable: false,
                                    origin: "scan",
                                };
                                self.report.read_any = true;
                                for (name, entry_value) in members {
                                    self.entry(address, name, entry_value, &kind);
                                }
                            }
                        }
                    }
                    address.pop();
                    // A reported table's members are entries, not nested docs.
                    continue;
                }
            }
            if value.is_object() {
                address.push(key.clone());
                self.scan(value, address);
                address.pop();
            }
        }
    }

    fn invalid_table(&mut self) {
        self.report.error(
            self.source.document,
            self.source.primary,
            &invalid("the entry table must be an object"),
        );
    }

    fn entry(&mut self, address: &[String], name: &str, value: &Value, kind: &RowKind) {
        let source = self.source;
        let id = entry_id(&source.identity, address, name);
        self.readers
            .entry(id.clone())
            .or_default()
            .insert(source.setup.id());
        let compat = kind
            .project
            .as_ref()
            .filter(|_| kind.scope == "project_local")
            .map_or_else(|| name.to_owned(), |key| format!("{key}::{name}"));
        if self.detail {
            self.report
                .entries
                .entry(compat)
                .or_insert_with(|| value.clone());
        }
        if let Some(index) = self.report.item_indexes.get(&id) {
            // Only a declared locator may make a row writable.
            if kind.writable {
                self.report.items[*index]["writable"] = Value::Bool(true);
            }
            return;
        }
        let mut item = json!({
            "id": id,
            "name": name,
            "path": source.path.display().to_string(),
            "scope": kind.scope,
            "project": kind.project,
            "writable": kind.writable,
            "origin": kind.origin,
            "revision": source.revision,
            "format": source.document.format,
        });
        if self.detail {
            item["value"] = value.clone();
        }
        self.report.item_indexes.insert(id, self.report.items.len());
        self.report.items.push(item);
    }
}

fn same_project(root: &Path, captured: &str) -> bool {
    let project = Path::new(captured);
    project == root
        || (project.is_absolute() && fs::canonicalize(project).is_ok_and(|path| path == root))
}

pub(super) fn entry_id(path: &Path, address: &[String], name: &str) -> String {
    let mut hash = blake3::Hasher::new_derive_key("mcpstore.client-config.entry.v1");
    for part in std::iter::once(path.as_os_str().as_encoded_bytes())
        .chain(address.iter().map(|key| key.as_bytes()))
        .chain(std::iter::once(name.as_bytes()))
    {
        hash.update(&(part.len() as u64).to_le_bytes());
        hash.update(part);
    }
    hash.finalize().to_hex().to_string()
}

/// Resolve the file + table address for an existing entry. Used by
/// host-owned mutations.
pub(super) fn resolve_entry_mutation(
    client_id: &str,
    workspace: Option<&Path>,
    selected_id: &str,
    name: &str,
) -> Result<EntryMutationTarget> {
    let setup = crate::agents::by_id(client_id)
        .ok_or_else(|| invalid(format!("Unknown client plugin: {client_id}")))?;
    let workspace = workspace.map(workspace_root).transpose()?;
    for document in setup.document_sections() {
        let path = match resolve_path(document, workspace.as_deref())? {
            Some(path) if path.is_file() => path,
            _ => continue,
        };
        let identity = fs::canonicalize(&path).map_err(|e| invalid(io_message(&path, &e)))?;
        let snapshot = open_snapshot(&identity)?;
        if snapshot.bytes.is_empty() {
            continue;
        }
        let parsed = parse_document(&document.format, &document.format, &snapshot.bytes)?;
        for locator in &document.locators {
            if let Some(address) = find_entry_address(&parsed, &locator.table, name) {
                if entry_id(&identity, &address, name) == selected_id {
                    return Ok(EntryMutationTarget {
                        path,
                        address,
                        format: document.format.clone(),
                        create_container: locator.create_container,
                        create_file: locator.create_file,
                    });
                }
            }
        }
    }
    Err(invalid(
        "the selected entry does not belong to a known document table",
    ))
}

/// Resolve the write target for a bare `add` into a declared scope. `None`
/// means "use the primary document" (default behaviour); `Some(None)` is
/// impossible — an unmatched/non-writable scope falls back to the primary.
/// `scope = "project_shared"` lands on the workspace-file locator so the panel
/// can honour a specific section; every other value keeps the primary.
pub(super) fn add_target(
    setup: &dyn ClientSetup,
    workspace: Option<&Path>,
    scope: Option<&str>,
) -> Result<Option<(PathBuf, Vec<String>, String, bool, bool)>> {
    if scope != Some("project_shared") {
        return Ok(None);
    }
    for document in setup.document_sections() {
        if document.workspace_file.is_none() {
            continue;
        }
        let locator = document
            .locators
            .iter()
            .find(|locator| locator.scope == Scope::ProjectShared);
        let Some(locator) = locator else {
            continue;
        };
        let path = match resolve_path(document, workspace)? {
            Some(path) => path,
            None => continue,
        };
        return Ok(Some((
            path,
            locator.table.clone(),
            document.format.clone(),
            locator.create_container,
            locator.create_file,
        )));
    }
    Ok(None)
}

/// Per-declared-document write targets: the section key the panel sends back on
/// add (`user` / `project_shared`), its resolved path, format, and current
/// content hash ("" when the file does not exist yet). One entry per declared
/// locator so the panel can write to a specific document instead of guessing.
pub(crate) fn declared_sections(
    setup: &dyn ClientSetup,
    workspace: Option<&Path>,
) -> Result<Vec<Value>> {
    let workspace = workspace.map(workspace_root).transpose()?;
    let mut out = Vec::new();
    for document in setup.document_sections() {
        let path = match resolve_path(document, workspace.as_deref()) {
            Ok(Some(path)) => path,
            Ok(None) => continue,
            Err(_) => continue,
        };
        let revision = match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_file() => open_snapshot(&path)
                .map(|snapshot| snapshot.revision)
                .unwrap_or_default(),
            _ => String::new(),
        };
        for locator in &document.locators {
            let (scope, project) = match locator.scope {
                Scope::User => ("user", None),
                Scope::ProjectShared => (
                    "project_shared",
                    workspace.as_deref().and_then(Path::to_str).map(str::to_owned),
                ),
                Scope::ProjectLocal => continue,
            };
            out.push(json!({
                "scope": scope,
                "project": project,
                "path": path.display().to_string(),
                "format": document.format,
                "revision": revision,
                "writable": true,
                "create_file": locator.create_file,
                "create_container": locator.create_container,
            }));
        }
    }
    Ok(out)
}

fn find_entry_address(node: &Value, segments: &[String], name: &str) -> Option<Vec<String>> {    match segments.split_first() {
        None => node
            .as_object()
            .filter(|map| map.contains_key(name))
            .map(|_| Vec::new()),
        Some((key, rest)) => {
            let mut address = find_entry_address(node.get(key)?, rest, name)?;
            address.insert(0, key.clone());
            Some(address)
        }
    }
}
