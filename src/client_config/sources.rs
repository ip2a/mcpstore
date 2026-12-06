use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

use serde_json::{json, Map, Value};

use super::{content_hash, invalid, io_message, parse_document, require_url};
use crate::agents::manifest_setup::{DocumentSection, Locator, Scope, TableSegment};
use crate::agents::ClientSetup;
use crate::{Error, FailureCode, Result};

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
            let mut state = TableReader {
                source,
                locator,
                workspace: workspace.as_deref(),
                report,
                readers: &mut readers,
                detail,
            };
            state.visit(parsed, &locator.table, &mut Vec::new(), None);
        }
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

struct TableReader<'a, 's> {
    source: &'a Source<'s>,
    locator: &'a Locator,
    workspace: Option<&'a Path>,
    report: &'a mut Report,
    readers: &'a mut HashMap<String, BTreeSet<&'static str>>,
    detail: bool,
}

impl TableReader<'_, '_> {
    fn visit(
        &mut self,
        node: &Value,
        segments: &[TableSegment],
        address: &mut Vec<String>,
        capture: Option<&str>,
    ) {
        match segments.split_first() {
            None => match node.as_object() {
                None => self.invalid_table(),
                Some(map) => {
                    self.report.read_any = true;
                    for (name, value) in map {
                        self.entry(address, capture, name, value);
                    }
                }
            },
            Some((TableSegment::Literal(key), rest)) => {
                if let Some(next) = node.get(key) {
                    address.push(key.clone());
                    self.visit(next, rest, address, capture);
                    address.pop();
                } else if node.is_object() {
                    self.report.read_any = true;
                } else {
                    self.invalid_table();
                }
            }
            Some((TableSegment::Capture { .. }, rest)) => {
                let Some(members) = node.as_object() else {
                    self.invalid_table();
                    return;
                };
                let mut matched = false;
                for (member, next) in members {
                    if self.locator.scope == Scope::ProjectLocal
                        && self
                            .workspace
                            .is_some_and(|root| !same_project(root, member))
                    {
                        continue;
                    }
                    matched = true;
                    address.push(member.clone());
                    self.visit(next, rest, address, Some(member));
                    address.pop();
                }
                if !matched {
                    self.report.read_any = true;
                }
            }
        }
    }

    fn invalid_table(&mut self) {
        self.report.error(
            self.source.document,
            self.source.primary,
            &invalid(format!(
                "locator {}: the entry table must be an object",
                self.locator.id
            )),
        );
    }

    fn entry(&mut self, address: &[String], capture: Option<&str>, name: &str, value: &Value) {
        let source = self.source;
        let id = entry_id(&source.identity, address, name);
        self.readers
            .entry(id.clone())
            .or_default()
            .insert(source.setup.id());
        if self.detail {
            let key = capture.map_or_else(|| name.to_owned(), |key| format!("{key}::{name}"));
            self.report
                .entries
                .entry(key)
                .or_insert_with(|| value.clone());
        }
        if let Some(index) = self.report.item_indexes.get(&id) {
            self.report.items[*index]["writable"] = Value::Bool(true);
            return;
        }
        let (scope, project) = match self.locator.scope {
            Scope::User => ("user", None),
            Scope::ProjectLocal => ("project_local", capture),
            Scope::ProjectShared => ("project_shared", self.workspace.and_then(Path::to_str)),
        };
        let mut item = json!({
            "id": id,
            "name": name,
            "path": source.path.display().to_string(),
            "scope": scope,
            "project": project,
            "writable": true,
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
            if let Some(address) =
                find_entry_address(&parsed, &locator.table, name, workspace.as_deref(), locator)
            {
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

fn find_entry_address(
    node: &Value,
    segments: &[TableSegment],
    name: &str,
    workspace: Option<&Path>,
    locator: &Locator,
) -> Option<Vec<String>> {
    match segments.split_first() {
        None => node
            .as_object()
            .filter(|map| map.contains_key(name))
            .map(|_| Vec::new()),
        Some((TableSegment::Literal(key), rest)) => {
            let next = node.get(key)?;
            let mut address = find_entry_address(next, rest, name, workspace, locator)?;
            address.insert(0, key.clone());
            Some(address)
        }
        Some((TableSegment::Capture { .. }, rest)) => {
            let members = node.as_object()?;
            for (member, next) in members {
                if locator.scope == Scope::ProjectLocal
                    && workspace.is_some_and(|root| !same_project(root, member))
                {
                    continue;
                }
                if let Some(mut address) = find_entry_address(next, rest, name, workspace, locator)
                {
                    address.insert(0, member.clone());
                    return Some(address);
                }
            }
            None
        }
    }
}
