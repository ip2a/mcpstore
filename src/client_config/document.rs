//! Entry-level document management for one client's MCP configuration.
//!
//! Reads return source-qualified items across all declared documents. The
//! compatibility `entries` projection keeps its scan-discovered project
//! prefixes.
//!
//! Mutations are host-owned. An `entry_id` selects the concrete file + table address
//! that produced the row; without one, `add` still lands on the primary
//! document (first existing candidate, else first declared path).
//!
//! Writes are atomic (same-directory temp file + rename, original mode
//! preserved) and hold an internal lock so panel operations on one document
//! serialize. JSON documents round-trip through `serde_json` (pretty, like
//! the wire's own writer); TOML documents go through `toml_edit`, keeping
//! comments and layout. Parser errors never echo source text.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

#[path = "sources.rs"]
mod sources;
use crate::agents::ClientSetup;
use crate::{Error, FailureCode, Result};
pub use sources::{client_inventory_documents, read_document_in_workspace};

use super::{content_hash, ConfigFormat};

/// Read one client's MCP document view: every parseable locator's entries,
/// merged, anchored on the manifest-selected primary document.
pub fn read_document(client_id: &str, url: &str) -> Result<Value> {
    read_document_in_workspace(client_id, url, None)
}

/// Apply one entry-level mutation (`add`/`edit`/`delete`) to a client's MCP
/// document and return the post-write view. `revision` must match the
/// document as last read; anything else is [`FailureCode::ConfigConflict`].
pub fn mutate_document(
    client_id: &str,
    url: &str,
    action: &str,
    name: &str,
    value: Option<Value>,
    revision: &str,
) -> Result<Value> {
    mutate_document_in_workspace(client_id, url, action, name, value, revision, None, None, None)
}

/// Apply one entry mutation. With `entry_id`, write the source table that
/// produced that row; otherwise `add` lands on `scope`'s declared table
/// (`user` → the primary document, `project_shared` → the workspace file),
/// defaulting to the primary document.
#[allow(clippy::too_many_arguments)]
pub fn mutate_document_in_workspace(
    client_id: &str,
    url: &str,
    action: &str,
    name: &str,
    value: Option<Value>,
    revision: &str,
    workspace: Option<&Path>,
    entry_id: Option<&str>,
    scope: Option<&str>,
) -> Result<Value> {
    let workspace = workspace.map(sources::workspace_root).transpose()?;
    let setup = registered(client_id)?;
    require_url(url)?;
    let action = Action::parse(action)?;
    if name.is_empty() {
        return Err(invalid("entry name must not be empty"));
    }
    let value = entry_value(action, value)?;

    let (path, address, format, allow_create_container, allow_create_file) =
        if let Some(selected) = entry_id {
            if action == Action::Add {
                return Err(invalid("add cannot target an existing entry ID"));
            }
            let target =
                sources::resolve_entry_mutation(client_id, workspace.as_deref(), selected, name)?;
            (
                target.path,
                target.address,
                target.format,
                target.create_container,
                target.create_file,
            )
        } else if let Some((path, address, format, container, file)) =
            sources::add_target(setup.as_ref(), workspace.as_deref(), scope)?
        {
            (path, address, format, container, file)
        } else {
            let path = writable_target(setup.as_ref())?
                .ok_or_else(|| no_writable_error(setup.as_ref()))?;
            (
                path,
                vec![setup.servers_key().to_owned()],
                match setup.format() {
                    ConfigFormat::Json => "json".to_owned(),
                    ConfigFormat::Toml => "toml".to_owned(),
                },
                setup.allows_create_container(),
                setup.allows_create_file(),
            )
        };

    let _lock = document_lock(&path)?;
    let stored = read_stored(&path)?;
    // An absent or zero-byte document is creatable: the view reported
    // revision "", and only `add` has something to create.
    let current = stored
        .as_deref()
        .filter(|bytes| !bytes.is_empty())
        .map_or_else(String::new, content_hash);
    if revision != current {
        return Err(Error::new(
            FailureCode::ConfigConflict,
            format!(
                "stale revision: the document changed since it was read (current revision {current})"
            ),
        ));
    }
    if stored.is_none() && !allow_create_file {
        return Err(invalid(format!(
            "{} does not allow creating its document file",
            setup.label()
        )));
    }
    let fresh: &[u8] = match format.as_str() {
        "toml" => b"",
        _ => b"{}",
    };
    let source = stored
        .as_deref()
        .filter(|bytes| !bytes.is_empty())
        .unwrap_or(fresh);
    let updated = match format.as_str() {
        "toml" => edit_toml(
            source,
            &address,
            allow_create_container,
            action,
            name,
            value.as_ref(),
        )?,
        _ => edit_json(
            source,
            &address,
            allow_create_container,
            action,
            name,
            value.as_ref(),
        )?,
    };
    write_atomic(&path, &updated, stored.is_none())?;
    read_document_in_workspace(client_id, url, workspace.as_deref())
}

// ---- shared plumbing ----

fn registered(client_id: &str) -> Result<std::sync::Arc<dyn ClientSetup>> {
    crate::agents::by_id(client_id).ok_or_else(|| {
        Error::new(
            FailureCode::InvalidInput,
            format!("Unknown client plugin: {client_id}"),
        )
    })
}

fn require_url(url: &str) -> Result<()> {
    if url.trim().is_empty() {
        Err(invalid("url must be a non-empty gateway URL"))
    } else {
        Ok(())
    }
}

fn invalid(message: impl Into<String>) -> Error {
    Error::new(FailureCode::InvalidInput, message.into())
}

/// The manifest-selected document path, or `None` only for detect-only
/// manifests. A declared-but-absent file stays a valid target: `add`
/// creates it. Symlinks and other non-regular files are refused: the
/// manifest declares plain config documents, and writing through a link
/// would escape them.
fn writable_target(setup: &dyn ClientSetup) -> Result<Option<PathBuf>> {
    let paths = crate::agents::expand_tilde(setup.writable_paths());
    let Some(path) = paths.iter().find(|p| p.is_file()).or_else(|| paths.first()) else {
        return Ok(None);
    };
    if let Ok(metadata) = fs::symlink_metadata(path) {
        if !metadata.is_file() {
            return Err(invalid(format!("{} is not a regular file", path.display())));
        }
    }
    Ok(Some(path.clone()))
}

fn no_writable_error(setup: &dyn ClientSetup) -> Error {
    let capability = if setup.document_sections().is_empty() {
        "detect-only"
    } else {
        "read-only"
    };
    invalid(format!(
        "{} is {capability}: no writable MCP config declared",
        setup.label()
    ))
}

/// The document body, or `None` when the declared path has no file yet;
/// the first `add` creates it.
fn read_stored(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(Error::new(FailureCode::Internal, io_message(path, &error))),
    }
}

fn io_message(path: &Path, error: &std::io::Error) -> String {
    format!("Failed to access {}: {}", path.display(), error)
}

fn parse_error(label: &str, error: &str) -> Error {
    let location = scrub(error);
    Error::new(
        FailureCode::ConfigInvalid,
        format!("{label} configuration format error: {location}"),
    )
}

// ---- mutation request ----

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    Add,
    Edit,
    Delete,
}

impl Action {
    fn parse(action: &str) -> Result<Self> {
        match action {
            "add" => Ok(Self::Add),
            "edit" => Ok(Self::Edit),
            "delete" => Ok(Self::Delete),
            other => Err(invalid(format!(
                "unknown action {other:?}; expected add, edit, or delete"
            ))),
        }
    }
}

fn entry_value(action: Action, value: Option<Value>) -> Result<Option<Value>> {
    match action {
        Action::Add | Action::Edit => match value {
            Some(value) if value.is_object() => Ok(Some(value)),
            Some(_) => Err(invalid("entry value must be a JSON object")),
            None => Err(invalid(if action == Action::Add {
                "add requires an entry value"
            } else {
                "edit requires an entry value"
            })),
        },
        Action::Delete if value.is_some() => Err(invalid("delete takes no entry value")),
        Action::Delete => Ok(None),
    }
}

// ---- internal serialization lock ----

/// Exclusive lock for one document, keyed by path hash under the app data
/// dir. Panel operations serialize; the lock file itself stays internal.
fn document_lock(path: &Path) -> Result<LockGuard> {
    let dir = crate::config::resolver::default_user_data_dir().join("locks");
    fs::create_dir_all(&dir)
        .map_err(|error| Error::new(FailureCode::Internal, io_message(&dir, &error)))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
    }
    let digest = blake3::hash(path.as_os_str().as_encoded_bytes());
    let lock_path = dir.join(format!("{}.lock", digest.to_hex()));
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|error| Error::new(FailureCode::Internal, io_message(&lock_path, &error)))?;
    fs2::FileExt::try_lock_exclusive(&file).map_err(|_| {
        Error::new(
            FailureCode::Internal,
            format!("another operation is editing {}; try again", path.display()),
        )
    })?;
    Ok(LockGuard(file))
}

struct LockGuard(fs::File);

impl Drop for LockGuard {
    fn drop(&mut self) {
        let _ = fs2::FileExt::unlock(&self.0);
    }
}

/// Temp file in the target's directory + rename: atomic, and the original
/// file's mode carries over to the replacement.
fn write_atomic(path: &Path, body: &[u8], create: bool) -> Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    // The first `add` may land in a parent that does not exist yet
    // (`.beta/config.toml` style declarations); create it.
    fs::create_dir_all(dir)
        .map_err(|error| Error::new(FailureCode::Internal, io_message(dir, &error)))?;
    let temp = tempfile::Builder::new()
        .prefix(".mcpstore-doc-")
        .suffix(".tmp")
        .tempfile_in(dir)
        .map_err(|error| Error::new(FailureCode::Internal, io_message(path, &error)))?;
    let mut file = temp.as_file();
    file.write_all(body)
        .and_then(|()| file.flush())
        .map_err(|error| Error::new(FailureCode::Internal, io_message(temp.path(), &error)))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = fs::metadata(path)
            .map(|metadata| metadata.permissions().mode())
            .unwrap_or(0o600);
        fs::set_permissions(temp.path(), fs::Permissions::from_mode(mode & 0o777))
            .map_err(|error| Error::new(FailureCode::Internal, io_message(temp.path(), &error)))?;
    }
    if create {
        return temp.persist_noclobber(path).map(|_| ()).map_err(|err| {
            if err.error.kind() == std::io::ErrorKind::AlreadyExists {
                Error::new(
                    FailureCode::ConfigConflict,
                    "The configuration file was created by another writer; reload it",
                )
            } else {
                Error::new(FailureCode::Internal, io_message(path, &err.error))
            }
        });
    }
    temp.persist(path).map_err(|error| {
        Error::new(
            FailureCode::Internal,
            format!("Failed to replace {}: {}", path.display(), error),
        )
    })?;
    Ok(())
}

// ---- response contract ----

/// Parse one document by its declared codec into JSON. TOML date-times are
/// surfaced as their string form so an unrelated entry's datetime never
/// breaks the view. `label` names the document in errors; source snippets
/// never echo.
fn parse_document(format: &str, label: &str, bytes: &[u8]) -> Result<Value> {
    match format {
        "toml" => {
            let text = std::str::from_utf8(bytes).map_err(|_| {
                Error::new(
                    FailureCode::ConfigInvalid,
                    format!("{label} configuration is not UTF-8"),
                )
            })?;
            let document: toml::Value =
                toml::from_str(text).map_err(|error| parse_error(label, &error.to_string()))?;
            let converted = serde_json::to_value(&document)
                .map_err(|error| parse_error(label, &error.to_string()))?;
            Ok(normalize_toml_datetimes(converted))
        }
        _ => serde_json::from_slice(bytes).map_err(|error| parse_error(label, &error.to_string())),
    }
}

fn normalize_toml_datetimes(value: Value) -> Value {
    const DATETIME_KEY: &str = "$__toml_private_datetime";
    match value {
        Value::Object(map) if map.len() == 1 && map.contains_key(DATETIME_KEY) => {
            map.into_iter().next().map(|(_, value)| value).unwrap()
        }
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(key, value)| (key, normalize_toml_datetimes(value)))
                .collect(),
        ),
        Value::Array(items) => {
            Value::Array(items.into_iter().map(normalize_toml_datetimes).collect())
        }
        other => other,
    }
}

// ---- JSON mutation ----

/// Parse, swap one entry in the addressed servers map, pretty-print.
/// Unrelated content survives semantically; byte layout is the writer's
/// own. Creating missing literal containers needs `create_container`.
fn edit_json(
    bytes: &[u8],
    address: &[String],
    allow_create_container: bool,
    action: Action,
    name: &str,
    value: Option<&Value>,
) -> Result<Vec<u8>> {
    let mut document: Value = serde_json::from_slice(bytes)
        .map_err(|error| parse_error("client document", &error.to_string()))?;
    if !document.is_object() {
        return Err(Error::new(
            FailureCode::ConfigInvalid,
            "client document root must be an object".to_string(),
        ));
    }
    let servers = json_table_mut(&mut document, address, allow_create_container, action, name)?;
    match action {
        Action::Add => {
            if servers.contains_key(name) {
                return Err(invalid(format!("Entry {name} already exists")));
            }
            servers.insert(
                name.to_string(),
                value.expect("add carries a value").clone(),
            );
        }
        Action::Edit => {
            if !servers.contains_key(name) {
                return Err(entry_missing(name));
            }
            servers.insert(
                name.to_string(),
                value.expect("edit carries a value").clone(),
            );
        }
        Action::Delete => {
            servers.remove(name).ok_or_else(|| entry_missing(name))?;
        }
    }
    serde_json::to_vec_pretty(&document)
        .map_err(|error| Error::new(FailureCode::Internal, error.to_string()))
}

fn json_table_mut<'a>(
    document: &'a mut Value,
    address: &[String],
    allow_create_container: bool,
    action: Action,
    name: &str,
) -> Result<&'a mut Map<String, Value>> {
    let mut cursor = document;
    for (index, key) in address.iter().enumerate() {
        let path = address[..=index].join(".");
        if cursor.get(key).is_none() {
            if action != Action::Add {
                return Err(entry_missing(name));
            }
            if !allow_create_container {
                return Err(invalid(format!(
                    "creating the {path} table is not allowed by the manifest"
                )));
            }
            cursor
                .as_object_mut()
                .ok_or_else(|| {
                    Error::new(
                        FailureCode::ConfigInvalid,
                        format!("Configuration field {path} must be an object"),
                    )
                })?
                .insert(key.clone(), Value::Object(Map::new()));
        }
        cursor = cursor.get_mut(key).ok_or_else(|| {
            Error::new(
                FailureCode::ConfigInvalid,
                format!("Configuration field {path} must be an object"),
            )
        })?;
    }
    cursor.as_object_mut().ok_or_else(|| {
        let path = address.join(".");
        Error::new(
            FailureCode::ConfigInvalid,
            format!("Configuration field {path} must be an object"),
        )
    })
}

fn entry_missing(name: &str) -> Error {
    invalid(format!("Entry {name} does not exist"))
}

/// First line of a parser error only: full messages embed source snippets.
fn scrub(message: &str) -> String {
    message
        .lines()
        .next()
        .unwrap_or("client document parse failed")
        .to_string()
}

// ---- TOML mutation: toml_edit keeps unrelated formatting verbatim ----

fn edit_toml(
    bytes: &[u8],
    address: &[String],
    allow_create_container: bool,
    action: Action,
    name: &str,
    value: Option<&Value>,
) -> Result<Vec<u8>> {
    let text = std::str::from_utf8(bytes).map_err(|_| {
        Error::new(
            FailureCode::ConfigInvalid,
            "client document is not UTF-8".to_string(),
        )
    })?;
    let mut document: toml_edit::DocumentMut =
        std::str::FromStr::from_str(text).map_err(|error: toml_edit::TomlError| {
            parse_error("client document", &error.to_string())
        })?;
    let servers = toml_table_item_mut(
        document.as_table_mut(),
        address,
        allow_create_container,
        action,
        name,
    )?;
    if let Some(inline) = servers.as_inline_table_mut() {
        edit_toml_inline(inline, action, name, value)?;
    } else if let Some(table) = servers.as_table_mut() {
        edit_toml_table(table, action, name, value)?;
    } else {
        let path = address.join(".");
        return Err(Error::new(
            FailureCode::ConfigInvalid,
            format!("Configuration field {path} must be a table"),
        ));
    }
    Ok(document.to_string().into_bytes())
}

fn toml_table_item_mut<'a>(
    root: &'a mut toml_edit::Table,
    address: &[String],
    allow_create_container: bool,
    action: Action,
    name: &str,
) -> Result<&'a mut toml_edit::Item> {
    let Some((key, rest)) = address.split_first() else {
        return Err(invalid("mutation address must not be empty"));
    };
    let path = address[..address.len() - rest.len()].join(".");
    if !root.contains_key(key) {
        if action != Action::Add {
            return Err(entry_missing(name));
        }
        if !allow_create_container {
            return Err(invalid(format!(
                "creating the {path} table is not allowed by the manifest"
            )));
        }
        root.insert(key, toml_edit::Item::Table(toml_edit::Table::new()));
    }
    let item = root.get_mut(key).expect("key just inserted or found");
    if rest.is_empty() {
        return Ok(item);
    }
    let next = item.as_table_mut().ok_or_else(|| {
        Error::new(
            FailureCode::ConfigInvalid,
            format!("Configuration field {path} must be a table"),
        )
    })?;
    toml_table_item_mut(next, rest, allow_create_container, action, name)
}

fn edit_toml_table(
    servers: &mut toml_edit::Table,
    action: Action,
    name: &str,
    value: Option<&Value>,
) -> Result<()> {
    match action {
        Action::Add => {
            if servers.contains_key(name) {
                return Err(invalid(format!("Entry {name} already exists")));
            }
            servers.insert(name, toml_entry(value.expect("add carries a value"))?);
        }
        Action::Edit => {
            if !servers.contains_key(name) {
                return Err(entry_missing(name));
            }
            servers.insert(name, toml_entry(value.expect("edit carries a value"))?);
        }
        Action::Delete => {
            if servers.remove(name).is_none() {
                return Err(entry_missing(name));
            }
        }
    }
    Ok(())
}

fn edit_toml_inline(
    servers: &mut toml_edit::InlineTable,
    action: Action,
    name: &str,
    value: Option<&Value>,
) -> Result<()> {
    match action {
        Action::Add => {
            if servers.contains_key(name) {
                return Err(invalid(format!("Entry {name} already exists")));
            }
            servers.insert(name, toml_value(value.expect("add carries a value"))?);
        }
        Action::Edit => {
            if !servers.contains_key(name) {
                return Err(entry_missing(name));
            }
            servers.insert(name, toml_value(value.expect("edit carries a value"))?);
        }
        Action::Delete => {
            if servers.remove(name).is_none() {
                return Err(entry_missing(name));
            }
        }
    }
    Ok(())
}

/// Entries inherit the servers container's shape: header-table servers get
/// sub-tables so `[mcp_servers.name]` stays header style; inline servers
/// get inline tables. Values are the client's own schema, verbatim.
fn toml_entry(value: &Value) -> Result<toml_edit::Item> {
    match value {
        Value::Object(map) => {
            let mut table = toml_edit::Table::new();
            for (key, entry) in map {
                table.insert(key, toml_entry(entry)?);
            }
            Ok(toml_edit::Item::Table(table))
        }
        other => Ok(toml_edit::Item::Value(toml_value(other)?)),
    }
}

fn toml_value(value: &Value) -> Result<toml_edit::Value> {
    use serde::Serialize as _;
    value
        .clone()
        .serialize(toml_edit::ser::ValueSerializer::new())
        .map_err(|error| {
            invalid(format!(
                "entry value rejected: {}",
                scrub(&error.to_string())
            ))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;
    use std::ffi::OsString;
    use std::sync::{LazyLock, Mutex, MutexGuard};

    const URL: &str = "https://mcp.example.com/sse";

    fn install_registry() {
        static INSTALL: LazyLock<()> = LazyLock::new(crate::agents::registry::install_for_tests);
        LazyLock::force(&INSTALL);
    }

    /// Fixture paths expand `$HOME`, and the lock dir rides on it too, so
    /// every HOME test gets a fresh temp home; the mutex serializes env
    /// access across the parallel harness.
    fn home_guard(tag: &str) -> HomeGuard {
        install_registry();
        static SERIAL: Mutex<()> = Mutex::new(());
        let serial = SERIAL.lock().unwrap_or_else(|error| error.into_inner());
        let root = std::env::temp_dir().join(format!("mcpstore-doc-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let previous_home = env::var_os("HOME");
        let previous_profile = env::var_os("USERPROFILE");
        env::set_var("HOME", &root);
        env::set_var("USERPROFILE", &root);
        HomeGuard {
            _serial: serial,
            root,
            previous_home,
            previous_profile,
        }
    }

    struct HomeGuard {
        _serial: MutexGuard<'static, ()>,
        root: PathBuf,
        previous_home: Option<OsString>,
        previous_profile: Option<OsString>,
    }

    impl Drop for HomeGuard {
        fn drop(&mut self) {
            match &self.previous_home {
                Some(home) => env::set_var("HOME", home),
                None => env::remove_var("HOME"),
            }
            match &self.previous_profile {
                Some(profile) => env::set_var("USERPROFILE", profile),
                None => env::remove_var("USERPROFILE"),
            }
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    impl HomeGuard {
        fn alpha(&self) -> PathBuf {
            self.root.join("alpha.json")
        }

        fn beta(&self) -> PathBuf {
            self.root.join(".beta").join("config.toml")
        }

        fn delta(&self) -> PathBuf {
            self.root.join("delta.json")
        }

        fn scoped(&self) -> PathBuf {
            self.root.join("scoped.json")
        }

        fn no_create(&self) -> PathBuf {
            self.root.join("no-create.json")
        }
    }

    fn write_document(path: &Path, body: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, body).unwrap();
    }

    fn read_revision(client_id: &str) -> String {
        read_document(client_id, URL).unwrap()["revision"]
            .as_str()
            .unwrap()
            .to_string()
    }

    #[test]
    fn read_json_view_reports_document_and_recommended() {
        let home = home_guard("read-json");
        write_document(
            &home.alpha(),
            r#"{
  "unrelated": {"keep": [1, 2]},
  "mcpServers": {"demo": {"command": "node"}}
}"#,
        );
        let view = read_document("alpha", URL).unwrap();
        assert_eq!(
            view["path"].as_str().unwrap(),
            home.alpha().display().to_string()
        );
        assert_eq!(view["format"], "json");
        assert_eq!(view["servers_key"], "mcpServers");
        assert_eq!(view["entries"]["demo"]["command"], "node");
        assert_eq!(
            view["recommended"],
            serde_json::json!({"url": URL, "type": "http"})
        );
        assert_eq!(view["url"], URL);
        assert_eq!(
            view["revision"],
            content_hash(&fs::read(home.alpha()).unwrap())
        );
    }

    #[test]
    fn read_declared_but_missing_reports_declared_shape() {
        let home = home_guard("read-missing");
        let view = read_document("alpha", URL).unwrap();
        assert_eq!(
            view["path"].as_str().unwrap(),
            home.alpha().display().to_string()
        );
        assert_eq!(view["format"], "json");
        assert_eq!(view["servers_key"], "mcpServers");
        assert_eq!(view["entries"], serde_json::json!({}));
        assert_eq!(view["revision"], "");
        assert!(view["recommended"].is_object());
    }

    #[test]
    fn read_detect_only_has_no_document() {
        let _home = home_guard("read-detect-only");
        let view = read_document("detected-only", URL).unwrap();
        assert_eq!(view["path"], Value::Null);
        assert_eq!(view["format"], Value::Null);
        assert_eq!(view["servers_key"], Value::Null);
        assert_eq!(view["entries"], serde_json::json!({}));
        assert_eq!(view["revision"], "");
        assert_eq!(view["recommended"], Value::Null);
    }

    #[test]
    fn read_without_gateway_has_null_recommended() {
        let home = home_guard("read-no-gateway");
        write_document(&home.delta(), r#"{"mcpServers": {}}"#);
        let view = read_document("delta", URL).unwrap();
        assert_eq!(view["recommended"], Value::Null);
        assert_eq!(view["entries"], serde_json::json!({}));
    }

    #[test]
    fn read_enumerates_user_and_scanned_project_tables() {
        let home = home_guard("read-scoped");
        write_document(
            &home.scoped(),
            r#"{
  "mcpServers": {"demo": {"command": "node"}},
  "projects": {
    "/work/a": {"mcpServers": {"alpha": {"command": "bun"}}},
    "/work/b": {"enabled": true, "mcpServers": {"beta": {"url": "http://x/mcp"}}}
  }
}"#,
        );
        // Without a selected workspace, scan-discovered project tables stay
        // hidden; only the declared user table is visible.
        let view = read_document("scoped", URL).unwrap();
        assert_eq!(
            view["path"].as_str().unwrap(),
            home.scoped().display().to_string()
        );
        assert_eq!(view["servers_key"], "mcpServers");
        assert_eq!(view["entries"]["demo"]["command"], "node");
        assert_eq!(view["entries"].as_object().unwrap().len(), 1);
        let items = view["items"].as_array().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["origin"], "declared");
        assert_eq!(items[0]["writable"], true);
        // Omitting a workspace skips only the workspace source.
        let diagnostics = view["diagnostics"].as_array().unwrap();
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert!(
            diagnostics[0].as_str().unwrap().contains("workspace"),
            "{diagnostics:?}"
        );
        // A bare mutation without entry_id stays on the primary user table.
        let revision = view["revision"].as_str().unwrap();
        let error =
            mutate_document("scoped", URL, "delete", "ghost", None, revision).unwrap_err();
        assert!(
            error.message().contains("does not exist"),
            "{}",
            error.message()
        );
        let edited = mutate_document(
            "scoped",
            URL,
            "edit",
            "demo",
            Some(serde_json::json!({"command": "deno"})),
            &revision,
        )
        .unwrap();
        assert_eq!(edited["entries"]["demo"]["command"], "deno");
    }

    #[test]
    fn scan_surfaces_project_tables_read_only_when_workspace_selected() {
        let home = home_guard("read-scanned");
        let a = home.root.join("project.a");
        fs::create_dir_all(&a).unwrap();
        write_document(
            &home.scoped(),
            &serde_json::json!({
                "mcpServers": {"demo": {"command": "node"}},
                "projects": {
                    a.to_str().unwrap(): {"mcpServers": {"alpha": {"command": "bun"}}},
                    "/somewhere/else": {"mcpServers": {"beta": {"command": "deno"}}}
                }
            })
            .to_string(),
        );
        let view = read_document_in_workspace("scoped", URL, Some(&a)).unwrap();
        assert_eq!(
            view["entries"]["demo"]["command"],
            "node",
            "user entries stay visible"
        );
        assert_eq!(
            view["entries"][format!("{}::alpha", a.to_str().unwrap())]["command"],
            "bun"
        );
        let items = view["items"].as_array().unwrap();
        assert_eq!(items.len(), 2, "other projects stay hidden: {items:?}");
        let local = items
            .iter()
            .find(|item| item["scope"] == "project_local")
            .unwrap();
        assert_eq!(local["name"], "alpha");
        assert_eq!(local["project"], a.to_str().unwrap());
        assert_eq!(local["origin"], "scan");
        assert_eq!(local["writable"], false);
        // Scan rows are never a write target, even by id.
        let error = mutate_document_in_workspace(
            "scoped",
            URL,
            "delete",
            "alpha",
            None,
            view["revision"].as_str().unwrap(),
            Some(&a),
            Some(local["id"].as_str().unwrap()),
            None,
        )
        .unwrap_err();
        assert!(
            error
                .message()
                .contains("does not belong to a known document table"),
            "{}",
            error.message()
        );
    }

    #[test]
    fn inventory_and_detail_keep_project_and_shared_definitions_distinct() {
        use serde_json::json;
        let home = home_guard("scopes-and-readers");
        let a = home.root.join("project.a");
        let b = home.root.join("project b");
        let value = json!({"url": "https://example.invalid"});
        for dir in [&a, &b] {
            write_document(
                &dir.join(".mcp.json"),
                &json!({"mcpServers": {"same": value}}).to_string(),
            );
        }
        write_document(
            &home.scoped(),
            &json!({
                "mcpServers": {"same": value}, "projects": {
                    a.to_str().unwrap(): {"mcpServers": {"same": value}},
                    b.to_str().unwrap(): {"mcpServers": {"same": value}}
                }
            })
            .to_string(),
        );
        let query =
            |workspace: &Path| read_document_in_workspace("scoped", URL, Some(workspace)).unwrap();
        let view = query(&a);
        let rows = view["items"].as_array().unwrap();
        assert_eq!(rows.len(), 3, "{view}");
        let row = |scope: &str| rows.iter().find(|item| item["scope"] == scope).unwrap();
        assert_eq!(row("user")["readers"], json!(["scoped", "scoped-reader"]));
        assert_eq!(row("user")["writable"], true);
        assert_eq!(row("project_local")["project"], a.to_str().unwrap());
        // Both plugins read the file, so both see the scanned project table.
        assert_eq!(row("project_local")["readers"], json!(["scoped", "scoped-reader"]));
        assert_eq!(row("project_shared")["writable"], true);
        assert_ne!(row("user")["id"], row("project_local")["id"]);
        assert_ne!(row("project_local")["id"], row("project_shared")["id"]);
        assert!(query(&b)["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["project"] == b.to_str().unwrap()));
        let reader = read_document_in_workspace("scoped-reader", URL, Some(&a)).unwrap();
        assert_eq!(reader["items"][0]["id"], row("user")["id"]);
        assert_eq!(reader["items"][0]["writable"], true);
        let inventory = client_inventory_documents(&crate::agents::all(), Some(&a)).unwrap();
        let summary = inventory["scoped"]["items"].as_array().unwrap();
        assert_eq!(summary.len(), 3);
        for (item, brief) in rows.iter().zip(summary) {
            assert_eq!(item["id"], brief["id"]);
            assert_eq!(item["readers"], brief["readers"]);
            assert!(brief.get("value").is_none());
        }
        let shared_rev = row("project_shared")["revision"].as_str().unwrap();
        let edit_shared = mutate_document_in_workspace(
            "scoped",
            URL,
            "edit",
            "same",
            Some(json!({"command": "shared"})),
            shared_rev,
            Some(&a),
            Some(row("project_shared")["id"].as_str().unwrap()),
            None,
        )
        .unwrap();
        assert_eq!(
            edit_shared["items"]
                .as_array()
                .unwrap()
                .iter()
                .find(|item| item["scope"] == "project_shared")
                .unwrap()["value"]["command"],
            "shared"
        );
        let edited = mutate_document_in_workspace(
            "scoped",
            URL,
            "edit",
            "same",
            Some(json!({"command": "updated"})),
            view["revision"].as_str().unwrap(),
            Some(&a),
            Some(row("user")["id"].as_str().unwrap()),
            None,
        )
        .unwrap();
        assert_eq!(edited["items"].as_array().unwrap().len(), 3);
        assert_eq!(query(&a)["entries"]["same"]["command"], "updated");
    }

    #[test]
    fn scoped_inventory_preserves_missing_and_empty_and_detect_only_boundaries() {
        use serde_json::json;
        let home = home_guard("missing-empty-sources");
        let marker = home.root.join("detect-marker");
        write_document(&marker, r#"{"mcpServers":{"hidden":{"command":"no"}}}"#);
        write_document(&home.scoped(), "{}");
        let inventory = client_inventory_documents(&crate::agents::all(), None).unwrap();
        assert_eq!(inventory["scoped"]["mcp_servers"], json!([]));
        assert_eq!(inventory["alpha"]["mcp_servers"], Value::Null);
        assert_eq!(inventory["detected-only"]["mcp_servers"], Value::Null);
        assert_eq!(inventory["detected-only"]["items"], json!([]));
        assert_eq!(
            read_document("detected-only", URL).unwrap()["items"],
            json!([])
        );
        assert!(
            crate::client_config::inspect_client_config("detected-only", &marker)
                .unwrap_err()
                .message()
                .contains("detect-only")
        );
        assert!(read_document_in_workspace("scoped", URL, Some(Path::new("."))).is_err());
        assert!(read_document_in_workspace("scoped", URL, Some(&marker)).is_err());
    }

    #[test]
    fn document_view_exposes_sections_and_add_targets_project_shared() {
        use serde_json::json;
        let home = home_guard("sections-add-target");
        let project = home.root.join("project");
        fs::create_dir_all(&project).unwrap();
        // `scoped` has a writable user table (~/scoped.json) plus a workspace
        // document (`project_shared`, .mcp.json per workspace root). Neither
        // locator allows file creation, so seed both files.
        write_document(&home.scoped(), r#"{"mcpServers": {}}"#);
        write_document(&project.join(".mcp.json"), r#"{"mcpServers": {}}"#);
        let view = read_document_in_workspace("scoped", URL, Some(&project)).unwrap();
        let sections = view["sections"].as_array().unwrap();
        assert!(
            sections.iter().any(|s| s["scope"] == "user"),
            "user section exposed: {sections:?}"
        );
        let shared = sections
            .iter()
            .find(|s| s["scope"] == "project_shared")
            .expect("project_shared section exposed");
        assert_eq!(shared["format"], "json");
        assert!(shared["revision"].as_str().unwrap().starts_with("blake3:"));

        // A bare add with scope=project_shared lands in the workspace file,
        // not the user document.
        let shared_rev = shared["revision"].as_str().unwrap().to_string();
        mutate_document_in_workspace(
            "scoped",
            URL,
            "add",
            "proj-only",
            Some(json!({"command": "node"})),
            &shared_rev,
            Some(&project),
            None,
            Some("project_shared"),
        )
        .unwrap();
        let workspace_file = project.join(".mcp.json");
        let body: Value = serde_json::from_slice(&fs::read(&workspace_file).unwrap()).unwrap();
        assert_eq!(body["mcpServers"]["proj-only"]["command"], "node");
        // The user document was untouched.
        let user_body: Value = serde_json::from_slice(&fs::read(home.scoped()).unwrap()).unwrap();
        assert!(user_body["mcpServers"].get("proj-only").is_none());

        // A bare add with no scope still lands on the primary (user) document.
        // (The user table's own revision is hashed from its real bytes; the
        // temp HOME lives under a symlinked /var on macOS, so recompute it
        // rather than trusting the section snapshot.)
        let user_rev = format!("blake3:{}", blake3::hash(&fs::read(home.scoped()).unwrap()).to_hex());
        mutate_document_in_workspace(
            "scoped",
            URL,
            "add",
            "user-only",
            Some(json!({"command": "node"})),
            &user_rev,
            Some(&project),
            None,
            None,
        )
        .unwrap();
        let user_body: Value = serde_json::from_slice(&fs::read(home.scoped()).unwrap()).unwrap();
        assert_eq!(user_body["mcpServers"]["user-only"]["command"], "node");
    }

    #[cfg(unix)]
    #[test]
    fn workspace_symlink_escape_is_diagnosed_without_losing_user_entries() {        let home = home_guard("workspace-escape");
        let project = home.root.join("project");
        fs::create_dir(&project).unwrap();
        write_document(&home.scoped(), r#"{"mcpServers":{"legit":{}}}"#);
        let outside = home.root.join("outside.json");
        write_document(&outside, r#"{"mcpServers":{"escaped":{}}}"#);
        std::os::unix::fs::symlink(outside, project.join(".mcp.json")).unwrap();
        let view = read_document_in_workspace("scoped", URL, Some(&project)).unwrap();
        assert_eq!(view["items"].as_array().unwrap().len(), 1);
        assert_eq!(view["items"][0]["name"], "legit");
        assert!(view["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d.as_str().unwrap().contains("escapes")));
    }

    #[test]
    fn mutate_refuses_creation_without_manifest_allowance() {
        let home = home_guard("no-create");
        // Missing file + create_file unset.
        let error = mutate_document(
            "no-create",
            URL,
            "add",
            "demo",
            Some(serde_json::json!({"command": "node"})),
            "",
        )
        .unwrap_err();
        assert!(
            error
                .message()
                .contains("does not allow creating its document file"),
            "{}",
            error.message()
        );
        // Existing file without the entry table + create_container unset.
        write_document(&home.no_create(), "{}");
        let revision = read_revision("no-create");
        let error = mutate_document(
            "no-create",
            URL,
            "add",
            "demo",
            Some(serde_json::json!({"command": "node"})),
            &revision,
        )
        .unwrap_err();
        assert!(
            error.message().contains("not allowed by the manifest"),
            "{}",
            error.message()
        );
    }

    #[test]
    fn read_malformed_documents_are_config_invalid_without_source_echo() {
        let home = home_guard("read-malformed");
        write_document(&home.alpha(), "{oops");
        let error = read_document("alpha", URL).unwrap_err();
        assert!(
            error.message().contains("format error"),
            "{}",
            error.message()
        );
        assert!(!error.message().contains("oops"));
        write_document(&home.beta(), "[mcp_servers\nbroken =");
        let error = read_document("beta", URL).unwrap_err();
        assert!(
            error.message().contains("format error"),
            "{}",
            error.message()
        );
        assert!(!error.message().contains("broken ="));
    }

    #[test]
    fn mutate_add_creates_servers_map_in_empty_document() {
        let home = home_guard("add-empty");
        write_document(&home.alpha(), "{}");
        let updated = mutate_document(
            "alpha",
            URL,
            "add",
            "demo",
            Some(serde_json::json!({"command": "node"})),
            &read_revision("alpha"),
        )
        .unwrap();
        let body = fs::read(home.alpha()).unwrap();
        let expected = serde_json::json!({"mcpServers": {"demo": {"command": "node"}}});
        assert_eq!(serde_json::to_vec_pretty(&expected).unwrap(), body);
        assert_eq!(updated["entries"]["demo"]["command"], "node");
    }

    #[test]
    fn mutate_add_creates_missing_declared_file() {
        let home = home_guard("add-create-json");
        assert_eq!(read_revision("alpha"), "");
        let updated = mutate_document(
            "alpha",
            URL,
            "add",
            "demo",
            Some(serde_json::json!({"command": "bun"})),
            "",
        )
        .unwrap();
        assert_eq!(
            updated["path"].as_str().unwrap(),
            home.alpha().display().to_string()
        );
        assert_eq!(
            read_document("alpha", URL).unwrap()["entries"]["demo"]["command"],
            "bun"
        );
    }

    #[test]
    fn mutate_add_creates_missing_declared_toml_file() {
        let home = home_guard("add-create-toml");
        mutate_document(
            "beta",
            URL,
            "add",
            "demo",
            Some(serde_json::json!({"command": "node"})),
            "",
        )
        .unwrap();
        let body = fs::read_to_string(home.beta()).unwrap();
        assert!(body.contains("[mcp_servers.demo]"), "{body}");
        assert!(body.contains("command"));
    }

    #[test]
    fn mutate_rejects_duplicates_and_stale_revisions() {
        let home = home_guard("add-conflicts");
        write_document(
            &home.alpha(),
            r#"{"mcpServers": {"demo": {"command": "node"}}}"#,
        );
        let revision = read_revision("alpha");
        let error = mutate_document(
            "alpha",
            URL,
            "add",
            "demo",
            Some(serde_json::json!({"command": "x"})),
            &revision,
        )
        .unwrap_err();
        assert!(
            error.message().contains("already exists"),
            "{}",
            error.message()
        );
        let error = mutate_document(
            "alpha",
            URL,
            "add",
            "fresh",
            Some(serde_json::json!({"command": "x"})),
            "stale",
        )
        .unwrap_err();
        assert!(
            error.message().contains("stale revision"),
            "{}",
            error.message()
        );
    }

    #[test]
    fn mutate_edit_and_delete_round_trip() {
        let home = home_guard("edit-delete");
        write_document(
            &home.alpha(),
            r#"{
  "unrelated": {"keep": true},
  "mcpServers": {"demo": {"command": "node"}}
}"#,
        );
        let revision = read_revision("alpha");
        let edited = mutate_document(
            "alpha",
            URL,
            "edit",
            "demo",
            Some(serde_json::json!({"command": "bun"})),
            &revision,
        )
        .unwrap();
        assert_eq!(edited["entries"]["demo"]["command"], "bun");
        let after_edit = read_document("alpha", URL).unwrap();
        let after_edit_body: Value =
            serde_json::from_slice(&fs::read(home.alpha()).unwrap()).unwrap();
        assert_eq!(after_edit_body["unrelated"]["keep"], true);
        assert_eq!(after_edit_body["mcpServers"]["demo"]["command"], "bun");
        assert_eq!(after_edit["revision"], edited["revision"]);
        let deleted = mutate_document(
            "alpha",
            URL,
            "delete",
            "demo",
            None,
            &after_edit["revision"].as_str().unwrap(),
        )
        .unwrap();
        assert_eq!(deleted["entries"], serde_json::json!({}));
        let body: Value = serde_json::from_slice(&fs::read(home.alpha()).unwrap()).unwrap();
        assert_eq!(body["unrelated"]["keep"], true);
        assert_eq!(body["mcpServers"], serde_json::json!({}));
    }

    #[test]
    fn mutate_rejects_bad_requests() {
        let home = home_guard("bad-requests");
        write_document(&home.alpha(), r#"{"mcpServers": {}}"#);
        let revision = read_revision("alpha");
        let cases = [
            (
                "upsert",
                "demo",
                Some(serde_json::json!({})),
                "unknown action",
            ),
            (
                "add",
                "",
                Some(serde_json::json!({})),
                "name must not be empty",
            ),
            (
                "add",
                "demo",
                Some(serde_json::json!([])),
                "must be a JSON object",
            ),
            ("add", "demo", None, "add requires an entry value"),
            (
                "delete",
                "demo",
                Some(serde_json::json!({})),
                "delete takes no entry value",
            ),
            (
                "edit",
                "ghost",
                Some(serde_json::json!({})),
                "does not exist",
            ),
            ("delete", "ghost", None, "does not exist"),
        ];
        for (action, name, value, needle) in cases {
            let error = mutate_document("alpha", URL, action, name, value, &revision).unwrap_err();
            assert!(
                error.message().contains(needle),
                "{action}: {}",
                error.message()
            );
        }
        let error = read_document("nope", URL).unwrap_err();
        assert!(
            error.message().contains("Unknown client plugin"),
            "{}",
            error.message()
        );
        let error = read_document("alpha", " ").unwrap_err();
        assert!(error.message().contains("non-empty"), "{}", error.message());
    }

    #[test]
    fn mutate_refuses_detect_only_client() {
        let _home = home_guard("detect-mutate");
        let error = mutate_document(
            "detected-only",
            URL,
            "add",
            "demo",
            Some(serde_json::json!({})),
            "",
        )
        .unwrap_err();
        assert!(
            error.message().contains("detect-only"),
            "{}",
            error.message()
        );
    }

    #[test]
    #[cfg(unix)]
    fn refuses_symlinked_document() {
        let home = home_guard("symlink");
        std::os::unix::fs::symlink(home.root.join("elsewhere.json"), home.alpha()).unwrap();
        let error = read_document("alpha", URL).unwrap_err();
        assert!(
            error.message().contains("not a regular file"),
            "{}",
            error.message()
        );
        let error = mutate_document("alpha", URL, "add", "demo", Some(serde_json::json!({})), "")
            .unwrap_err();
        assert!(
            error.message().contains("not a regular file"),
            "{}",
            error.message()
        );
    }

    #[test]
    fn toml_mutations_preserve_comments_and_untouched_entries() {
        let home = home_guard("toml-layout");
        write_document(
            &home.beta(),
            r#"# user comment
[profile]
name = 'x'

[mcp_servers.demo]
command = 'node'
args = ['a'] # trailing comment
"#,
        );
        let view = read_document("beta", URL).unwrap();
        assert_eq!(view["format"], "toml");
        assert_eq!(view["entries"]["demo"]["args"][0], "a");
        let edited = mutate_document(
            "beta",
            URL,
            "edit",
            "demo",
            Some(serde_json::json!({"command": "bun", "url": URL})),
            &view["revision"].as_str().unwrap(),
        )
        .unwrap();
        assert_eq!(edited["entries"]["demo"]["command"], "bun");
        let body = fs::read_to_string(home.beta()).unwrap();
        assert!(body.contains("# user comment"), "{body}");
        assert!(body.contains("name = 'x'"));
        assert!(body.contains("command = \"bun\""));
        let added = mutate_document(
            "beta",
            URL,
            "add",
            "fresh",
            Some(serde_json::json!({"command": "deno"})),
            &edited["revision"].as_str().unwrap(),
        )
        .unwrap();
        let body = fs::read_to_string(home.beta()).unwrap();
        assert!(body.contains("# user comment"));
        assert!(body.contains("[mcp_servers.fresh]"), "{body}");
        assert!(body.contains("deno"));
        let deleted = mutate_document(
            "beta",
            URL,
            "delete",
            "demo",
            None,
            &added["revision"].as_str().unwrap(),
        )
        .unwrap();
        assert_eq!(deleted["entries"]["fresh"]["command"], "deno");
        let body = fs::read_to_string(home.beta()).unwrap();
        assert!(body.contains("# user comment"));
        assert!(!body.contains("'node'"), "{body}");
    }

    #[test]
    fn toml_inline_servers_round_trip() {
        let home = home_guard("toml-inline");
        write_document(
            &home.beta(),
            "# inline\nmcp_servers = { demo = { command = 'node' } }\n",
        );
        let view = read_document("beta", URL).unwrap();
        let edited = mutate_document(
            "beta",
            URL,
            "edit",
            "demo",
            Some(serde_json::json!({"command": "bun"})),
            &view["revision"].as_str().unwrap(),
        )
        .unwrap();
        let body = fs::read_to_string(home.beta()).unwrap();
        assert!(body.contains("# inline"));
        assert!(body.contains("mcp_servers = {"), "{body}");
        assert_eq!(edited["entries"]["demo"]["command"], "bun");
    }

    #[test]
    fn toml_datetime_entries_do_not_break_the_view() {
        let home = home_guard("toml-datetime");
        write_document(
            &home.beta(),
            "[mcp_servers.demo]\ncommand = 'node'\ninstalled = 2024-01-01\n",
        );
        let view = read_document("beta", URL).unwrap();
        assert_eq!(view["entries"]["demo"]["installed"], "2024-01-01");
    }

    #[test]
    #[cfg(unix)]
    fn mutation_preserves_file_mode() {
        use std::os::unix::fs::PermissionsExt as _;
        let home = home_guard("mode");
        write_document(&home.alpha(), r#"{"mcpServers": {}}"#);
        fs::set_permissions(&home.alpha(), fs::Permissions::from_mode(0o640)).unwrap();
        let revision = read_revision("alpha");
        mutate_document(
            "alpha",
            URL,
            "add",
            "demo",
            Some(serde_json::json!({"command": "node"})),
            &revision,
        )
        .unwrap();
        let mode = fs::metadata(home.alpha()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o640);
    }

    #[test]
    fn mutation_serializes_on_the_internal_lock() {
        // Same-process `flock` re-acquires on Darwin, so contention is
        // proven against a real second process: a helper test in this
        // binary holds the lock until released.
        let home = home_guard("lock");
        write_document(&home.alpha(), r#"{"mcpServers": {}}"#);
        let locked = home.root.join("lock-held");
        let release = home.root.join("lock-release");
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "client_config::document::tests::holds_internal_lock_for_parent",
                "--test-threads",
                "1",
            ])
            .env("MCPSTORE_LOCK_CHILD_PATH", home.alpha())
            .env("MCPSTORE_LOCK_HELD", &locked)
            .env("MCPSTORE_LOCK_RELEASE", &release)
            .spawn()
            .unwrap();
        for _ in 0..400 {
            if locked.exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        assert!(locked.exists(), "helper never acquired the document lock");
        let revision = read_revision("alpha");
        let error = mutate_document(
            "alpha",
            URL,
            "add",
            "demo",
            Some(serde_json::json!({})),
            &revision,
        )
        .unwrap_err();
        assert!(error.message().contains("try again"), "{}", error.message());
        fs::write(&release, b"").unwrap();
        let _ = child.wait();
        mutate_document(
            "alpha",
            URL,
            "add",
            "demo",
            Some(serde_json::json!({"command": "node"})),
            &revision,
        )
        .unwrap();
        assert_eq!(
            read_document("alpha", URL).unwrap()["entries"]["demo"]["command"],
            "node"
        );
    }

    /// Lock-holder helper for `mutation_serializes_on_the_internal_lock`;
    /// a no-op unless spawned by that test with the env vars it needs.
    #[test]
    fn holds_internal_lock_for_parent() {
        let Ok(path) = env::var("MCPSTORE_LOCK_CHILD_PATH") else {
            return;
        };
        let Some(held) = env::var_os("MCPSTORE_LOCK_HELD") else {
            return;
        };
        let release = env::var_os("MCPSTORE_LOCK_RELEASE");
        let guard = document_lock(Path::new(&path)).unwrap();
        fs::write(held, b"").unwrap();
        for _ in 0..400 {
            if release
                .as_ref()
                .is_some_and(|path| Path::new(path).exists())
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        drop(guard);
    }
}
