//! Manifest-based client setup: a declarative `plugin.toml` drives everything
//! the store needs to detect a coding client and manage its MCP configuration.
//! No per-client Rust code: adding a client is adding a manifest.
//!
//! This host speaks spec 4 only: `[[documents]]` with literal-key
//! `[[documents.locators]]` plus named `[import_profiles.*]` /
//! `[gateway_profiles.*]`. A v2 `[config]` / `[gateway]` manifest or a v3
//! `{ capture = ... }` table segment is an unknown-field error, never a
//! compatibility path. Per-project tables a client aggregates inside one
//! file (e.g. `projects.*.mcpServers`) are not declared at all: the host
//! discovers them by scanning each parsed document for well-known entry
//! table names, and they stay read-only.
//!
//! Legacy call points that still need one writer (import, wiring, bare add)
//! are served by the manifest's **primary locator**: the first locator whose
//! document has file candidates. Its document supplies format, candidates and
//! the entry table key; its profiles supply import and gateway-entry
//! semantics. The host owns editability; plugins describe positions only.

use std::collections::HashMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::agents::{as_object, build_service, reject_unsupported, ClientSetup};
use crate::client_config::{string_map, ConfigFormat};
use crate::{Error, FailureCode, Result, ServerConfig};

/// Plugin manifest parsed from `plugin.toml`, protocol version 4.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginManifest {
    pub plugin: PluginMetadata,
    #[serde(default)]
    pub documents: Vec<DocumentSection>,
    #[serde(default)]
    pub import_profiles: HashMap<String, ImportProfile>,
    #[serde(default)]
    pub gateway_profiles: HashMap<String, GatewayProfile>,
    pub discover: DiscoverSection,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginMetadata {
    pub id: String,
    pub label: String,
    pub spec_version: u32,
    /// Plugin content version ("MAJOR.MINOR.PATCH"); compared against the
    /// market index for update hints.
    pub plugin_version: String,
    #[serde(default)]
    pub description: Option<String>,
    /// Brand icon file inside the plugin directory. Ships only with its
    /// provenance: `icon` and `icon_source` must appear together.
    #[serde(default)]
    pub icon: Option<String>,
    /// Where `icon` came from (official site, brand kit, license note).
    #[serde(default)]
    pub icon_source: Option<String>,
}

/// One MCP document: a file (ordered candidates, `~` expanded, first existing
/// wins) or a workspace file (one instance per selected workspace root),
/// plus the locators that name entry tables inside it.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DocumentSection {
    pub id: String,
    /// Strict codec for the whole document: "json" or "toml".
    pub format: String,
    #[serde(default)]
    pub candidates: Vec<String>,
    #[serde(default)]
    pub candidates_macos: Vec<String>,
    #[serde(default)]
    pub candidates_linux: Vec<String>,
    #[serde(default)]
    pub candidates_windows: Vec<String>,
    /// Fixed path relative to each workspace root (e.g. `.mcp.json`).
    /// Exclusive with `candidates`.
    #[serde(default)]
    pub workspace_file: Option<String>,
    pub locators: Vec<Locator>,
}

/// Identity of each resolved entry-table instance. Manifests declare only
/// `user` and `project_shared`; `ProjectLocal` is produced exclusively by the
/// host's well-known-table scan over parsed documents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    User,
    ProjectLocal,
    ProjectShared,
}

/// Names one entry table inside a document: a literal key path from the
/// document root to the name-to-entry object.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Locator {
    pub id: String,
    pub table: Vec<String>,
    pub scope: Scope,
    /// Allow creating the missing document file on explicit add.
    #[serde(default)]
    pub create_file: bool,
    /// Allow creating missing literal containers along the table path on
    /// explicit add.
    #[serde(default)]
    pub create_container: bool,
    #[serde(default)]
    pub import_profile: Option<String>,
    #[serde(default)]
    pub gateway_profile: Option<String>,
}

/// Named reusable import-mapping rule, referenced by locators.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImportProfile {
    pub supported_fields: Vec<String>,
    /// How the `command` field is written: a single string, or an array whose
    /// first element is the executable.
    #[serde(default)]
    pub command_shape: CommandShape,
    /// The key holding the environment map, when it is not `env`.
    #[serde(default)]
    pub env_key: Option<String>,
    /// When present, an entry's `type` must be one of these values, and the
    /// field it maps to (`command` or `url`) must be set. A type value outside
    /// the map is rejected.
    #[serde(default)]
    pub type_map: Option<HashMap<String, String>>,
    /// Refuse entries the user disabled in the client itself.
    #[serde(default)]
    pub reject_disabled: bool,
}

/// Named reusable gateway-entry shape, referenced by locators. Declaring one
/// means the client supports remote entries; there is no separate flag.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GatewayProfile {
    pub url_key: String,
    #[serde(default)]
    pub extra: HashMap<String, Value>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CommandShape {
    #[default]
    String,
    Array,
}

/// Serialized entry-shape rules handed to the panel so it can render an add
/// form that writes entries in this client's native schema.
#[derive(Debug, Clone, Serialize)]
pub struct EntrySchema {
    pub supported_fields: Vec<String>,
    pub command_shape: CommandShape,
    pub env_key: String,
    /// type value → `command` | `url`; empty when the client has no type map.
    pub type_map: HashMap<String, String>,
    /// Fixed members a gateway (remote) entry carries; empty when unsupported.
    pub gateway_extra: HashMap<String, Value>,
    /// Key holding the gateway URL in a remote entry (`None` = no remote support).
    pub gateway_url_key: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DiscoverSection {
    #[serde(default)]
    pub config_paths: Vec<String>,
    #[serde(default)]
    pub config_paths_macos: Vec<String>,
    #[serde(default)]
    pub config_paths_linux: Vec<String>,
    #[serde(default)]
    pub config_paths_windows: Vec<String>,
    #[serde(default)]
    pub config_dirs: Vec<String>,
    #[serde(default)]
    pub config_dirs_macos: Vec<String>,
    #[serde(default)]
    pub config_dirs_linux: Vec<String>,
    #[serde(default)]
    pub config_dirs_windows: Vec<String>,
    #[serde(default)]
    pub cli_commands: Vec<String>,
}

impl DocumentSection {
    /// File candidates for the current platform: the per-OS override list
    /// when set, else the base list.
    pub fn platform_candidates(&self) -> Vec<PathBuf> {
        ManifestSetup::platform_paths(
            &self.candidates,
            &self.candidates_macos,
            &self.candidates_linux,
            &self.candidates_windows,
        )
    }
}

impl DiscoverSection {
    /// Config file candidates for the current platform: the per-OS override
    /// list when set, else the base list.
    pub fn platform_config_paths(&self) -> Vec<PathBuf> {
        ManifestSetup::platform_paths(
            &self.config_paths,
            &self.config_paths_macos,
            &self.config_paths_linux,
            &self.config_paths_windows,
        )
    }

    /// Config dir candidates for the current platform.
    pub fn platform_config_dirs(&self) -> Vec<PathBuf> {
        ManifestSetup::platform_paths(
            &self.config_dirs,
            &self.config_dirs_macos,
            &self.config_dirs_linux,
            &self.config_dirs_windows,
        )
    }

    /// First discover template for this platform (path, then dir, then CLI).
    /// Unexpanded (`~/.codex/config.toml`) — for UI when nothing is detected.
    pub fn primary_template(&self) -> Option<String> {
        ManifestSetup::platform_path_strings(
            &self.config_paths,
            &self.config_paths_macos,
            &self.config_paths_linux,
            &self.config_paths_windows,
        )
        .into_iter()
        .chain(ManifestSetup::platform_path_strings(
            &self.config_dirs,
            &self.config_dirs_macos,
            &self.config_dirs_linux,
            &self.config_dirs_windows,
        ))
        .next()
        .or_else(|| self.cli_commands.first().cloned())
    }
}

/// A [`ClientSetup`] built from a manifest. The strings the trait hands out as
/// `&'static` are leaked once here, at construction; a setup lives for the
/// process lifetime, so nothing is reclaimed and nothing leaks per call.
#[derive(Debug)]
pub struct ManifestSetup {
    id: &'static str,
    label: &'static str,
    servers_key: &'static str,
    supported_fields: &'static [&'static str],
    cli_commands: &'static [&'static str],
    manifest: PluginManifest,
    /// (document index, locator index) of the primary file-based locator.
    primary: Option<(usize, usize)>,
}

fn leak_str(value: &str) -> &'static str {
    Box::leak(value.to_string().into_boxed_str())
}

fn leak_strs(values: &[String]) -> &'static [&'static str] {
    Box::leak(
        values
            .iter()
            .map(|value| leak_str(value))
            .collect::<Vec<_>>()
            .into_boxed_slice(),
    )
}

/// Exactly three non-empty digit segments: "MAJOR.MINOR.PATCH".
pub(crate) fn valid_plugin_version(version: &str) -> bool {
    let mut parts = version.split('.');
    for _ in 0..3 {
        match parts.next() {
            Some(part) if !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()) => {}
            _ => return false,
        }
    }
    parts.next().is_none()
}

impl ManifestSetup {
    /// Parse and validate one manifest from TOML source.
    pub fn from_toml(source: &str) -> Result<Self> {
        let manifest: PluginManifest = toml::from_str(source).map_err(|e| {
            Error::new(
                FailureCode::Internal,
                format!("invalid plugin manifest: {e}"),
            )
        })?;

        let id = &manifest.plugin.id;
        if manifest.plugin.spec_version != 4 {
            return Err(Error::new(
                FailureCode::Internal,
                format!(
                    "plugin {id}: unsupported spec_version {}, want 4",
                    manifest.plugin.spec_version
                ),
            ));
        }
        if !valid_plugin_version(&manifest.plugin.plugin_version) {
            return Err(Error::new(
                FailureCode::Internal,
                format!(
                    "plugin {id}: plugin_version {:?} must be MAJOR.MINOR.PATCH",
                    manifest.plugin.plugin_version
                ),
            ));
        }
        if manifest.plugin.icon.is_some() != manifest.plugin.icon_source.is_some() {
            return Err(Error::new(
                FailureCode::Internal,
                format!("plugin {id}: icon and icon_source must appear together"),
            ));
        }
        if manifest.discover.discover_is_empty() {
            return Err(Error::new(
                FailureCode::Internal,
                format!(
                    "plugin {id}: [discover] must list config_paths, config_dirs, or cli_commands"
                ),
            ));
        }

        let mut document_ids = std::collections::HashSet::new();
        for document in manifest.documents.iter() {
            match document.format.as_str() {
                "json" | "toml" => {}
                other => {
                    return Err(Error::new(
                        FailureCode::Internal,
                        format!(
                            "plugin {id}: document {}: unknown format {other:?}",
                            document.id
                        ),
                    ))
                }
            }
            if !document_ids.insert(document.id.as_str()) {
                return Err(Error::new(
                    FailureCode::Internal,
                    format!("plugin {id}: duplicate document id {}", document.id),
                ));
            }
            let has_candidates = !document.candidates.is_empty()
                || !document.candidates_macos.is_empty()
                || !document.candidates_linux.is_empty()
                || !document.candidates_windows.is_empty();
            if document.workspace_file.is_some() {
                if has_candidates {
                    return Err(Error::new(
                        FailureCode::Internal,
                        format!(
                            "plugin {id}: document {}: workspace_file is exclusive with candidates",
                            document.id
                        ),
                    ));
                }
            } else if !has_candidates {
                return Err(Error::new(
                    FailureCode::Internal,
                    format!(
                        "plugin {id}: document {} must declare candidates or a workspace_file",
                        document.id
                    ),
                ));
            }
            if document.locators.is_empty() {
                return Err(Error::new(
                    FailureCode::Internal,
                    format!(
                        "plugin {id}: document {} must declare at least one locator",
                        document.id
                    ),
                ));
            }
            let mut locator_ids = std::collections::HashSet::new();
            for locator in &document.locators {
                if !locator_ids.insert(locator.id.as_str()) {
                    return Err(Error::new(
                        FailureCode::Internal,
                        format!(
                            "plugin {id}: duplicate locator id {} in document {}",
                            locator.id, document.id
                        ),
                    ));
                }
                if locator.scope == Scope::ProjectLocal {
                    return Err(Error::new(
                        FailureCode::Internal,
                        format!(
                            "plugin {id}: locator {} declares scope project_local; per-project tables are discovered by the host scan, not declared",
                            locator.id
                        ),
                    ));
                }
                if locator.scope == Scope::ProjectShared && document.workspace_file.is_none() {
                    return Err(Error::new(
                        FailureCode::Internal,
                        format!(
                            "plugin {id}: locator {} has scope project_shared but document {} has no workspace_file",
                            locator.id, document.id
                        ),
                    ));
                }
                if let Some(name) = &locator.import_profile {
                    if !manifest.import_profiles.contains_key(name) {
                        return Err(Error::new(
                            FailureCode::Internal,
                            format!(
                                "plugin {id}: locator {} references unknown import_profile {name:?}",
                                locator.id
                            ),
                        ));
                    }
                }
                if let Some(name) = &locator.gateway_profile {
                    if !manifest.gateway_profiles.contains_key(name) {
                        return Err(Error::new(
                            FailureCode::Internal,
                            format!(
                                "plugin {id}: locator {} references unknown gateway_profile {name:?}",
                                locator.id
                            ),
                        ));
                    }
                }
            }
        }
        for (name, profile) in &manifest.gateway_profiles {
            if profile.extra.contains_key(&profile.url_key) {
                return Err(Error::new(
                    FailureCode::Internal,
                    format!("plugin {id}: gateway profile {name}: extra repeats url_key"),
                ));
            }
        }

        let primary = manifest
            .documents
            .iter()
            .enumerate()
            .flat_map(|(di, document)| {
                document
                    .locators
                    .iter()
                    .enumerate()
                    .map(move |(li, locator)| (di, li, locator))
            })
            .find(|(di, _, locator)| {
                manifest.documents[*di].workspace_file.is_none() && !locator.table.is_empty()
            })
            .map(|(di, li, _)| (di, li));
        let primary_locator = primary.map(|(di, li)| &manifest.documents[di].locators[li]);
        let supported_fields = primary_locator
            .and_then(|locator| locator.import_profile.as_deref())
            .map(|name| &manifest.import_profiles[name].supported_fields)
            .map(|fields| leak_strs(fields))
            .unwrap_or(&[]);
        let servers_key = primary_locator.map(|locator| leak_str(&locator.table[0])).unwrap_or_default();

        Ok(Self {
            id: leak_str(id),
            label: leak_str(&manifest.plugin.label),
            servers_key,
            supported_fields,
            cli_commands: leak_strs(&manifest.discover.cli_commands),
            manifest,
            primary,
        })
    }

    fn primary_document(&self) -> Option<&DocumentSection> {
        self.primary.map(|(di, _)| &self.manifest.documents[di])
    }

    fn primary_locator(&self) -> Option<&Locator> {
        self.primary
            .map(|(di, li)| &self.manifest.documents[di].locators[li])
    }

    fn primary_import_profile(&self) -> Option<&ImportProfile> {
        self.primary_locator()?
            .import_profile
            .as_deref()
            .map(|name| &self.manifest.import_profiles[name])
    }

    fn primary_gateway_profile(&self) -> Option<&GatewayProfile> {
        self.primary_locator()?
            .gateway_profile
            .as_deref()
            .map(|name| &self.manifest.gateway_profiles[name])
    }

    /// Content version from the manifest; shown in UI, compared against market.
    pub fn plugin_version(&self) -> &str {
        &self.manifest.plugin.plugin_version
    }

    /// Plugin specification version the manifest declares.
    pub fn spec_version(&self) -> u32 {
        self.manifest.plugin.spec_version
    }

    /// Declared brand icon file, only when its provenance shipped with it.
    pub fn icon_file(&self) -> Option<&str> {
        self.manifest.plugin.icon.as_deref()
    }

    /// Paths for the current platform: the per-OS override list when set, else the base list.
    fn platform_path_strings(
        base: &[String],
        macos: &[String],
        linux: &[String],
        windows: &[String],
    ) -> Vec<String> {
        let paths = if cfg!(target_os = "macos") && !macos.is_empty() {
            macos
        } else if cfg!(target_os = "linux") && !linux.is_empty() {
            linux
        } else if cfg!(target_os = "windows") && !windows.is_empty() {
            windows
        } else {
            base
        };
        paths.to_vec()
    }

    fn platform_paths(
        base: &[String],
        macos: &[String],
        linux: &[String],
        windows: &[String],
    ) -> Vec<PathBuf> {
        Self::platform_path_strings(base, macos, linux, windows)
            .into_iter()
            .map(PathBuf::from)
            .collect()
    }

    fn string_parts(&self, value: Option<&Value>, name: &str, field: &str) -> Result<Vec<String>> {
        let Some(value) = value else {
            return Ok(Vec::new());
        };
        value
            .as_array()
            .ok_or_else(|| {
                Error::new(
                    FailureCode::Internal,
                    format!("Service {name} {field} must be an array of strings"),
                )
            })?
            .iter()
            .map(|part| {
                part.as_str().map(str::to_owned).ok_or_else(|| {
                    Error::new(
                        FailureCode::Internal,
                        format!("Service {name} {field} must be an array of strings"),
                    )
                })
            })
            .collect()
    }

    fn extract_command(
        &self,
        profile: &ImportProfile,
        name: &str,
        object: &Map<String, Value>,
    ) -> Result<(Option<String>, Vec<String>)> {
        match object.get("command") {
            None => Ok((None, Vec::new())),
            Some(value) => match profile.command_shape {
                CommandShape::String => {
                    let command = value.as_str().ok_or_else(|| {
                        Error::new(
                            FailureCode::Internal,
                            format!("Service {name} command must be a string"),
                        )
                    })?;
                    let args = self.string_parts(object.get("args"), name, "args")?;
                    Ok((Some(command.to_owned()), args))
                }
                CommandShape::Array => {
                    let mut parts = self.string_parts(Some(value), name, "command")?;
                    if parts.is_empty() {
                        return Err(Error::new(
                            FailureCode::Internal,
                            format!("Service {name} command cannot be empty"),
                        ));
                    }
                    let executable = parts.remove(0);
                    Ok((Some(executable), parts))
                }
            },
        }
    }
}

impl DiscoverSection {
    fn discover_is_empty(&self) -> bool {
        self.config_paths.is_empty()
            && self.config_paths_macos.is_empty()
            && self.config_paths_linux.is_empty()
            && self.config_paths_windows.is_empty()
            && self.config_dirs.is_empty()
            && self.config_dirs_macos.is_empty()
            && self.config_dirs_linux.is_empty()
            && self.config_dirs_windows.is_empty()
            && self.cli_commands.is_empty()
    }
}

impl ClientSetup for ManifestSetup {
    fn id(&self) -> &'static str {
        self.id
    }

    fn label(&self) -> &'static str {
        self.label
    }

    fn format(&self) -> ConfigFormat {
        match self
            .primary_document()
            .map(|document| document.format.as_str())
        {
            Some("toml") => ConfigFormat::Toml,
            _ => ConfigFormat::Json,
        }
    }

    fn servers_key(&self) -> &'static str {
        self.servers_key
    }

    fn supported_fields(&self) -> &'static [&'static str] {
        self.supported_fields
    }

    fn entry_schema(&self) -> Option<EntrySchema> {
        let profile = self.primary_import_profile()?;
        let gateway = self.primary_gateway_profile();
        Some(EntrySchema {
            supported_fields: profile.supported_fields.clone(),
            command_shape: profile.command_shape,
            env_key: profile.env_key.clone().unwrap_or_else(|| "env".to_string()),
            type_map: profile.type_map.clone().unwrap_or_default(),
            gateway_extra: gateway.map(|p| p.extra.clone()).unwrap_or_default(),
            gateway_url_key: gateway.map(|p| p.url_key.clone()),
        })
    }

    fn entry_value(&self, url: &str) -> Result<Value> {
        let Some(profile) = self.primary_gateway_profile() else {
            return Err(Error::new(
                FailureCode::Internal,
                format!("{} does not support remote MCP servers", self.label),
            ));
        };
        let mut entry = Map::new();
        entry.insert(profile.url_key.clone(), json!(url));
        for (key, value) in &profile.extra {
            entry.insert(key.clone(), value.clone());
        }
        Ok(Value::Object(entry))
    }

    fn import_service(&self, name: &str, value: &Value) -> Result<ServerConfig> {
        let Some(profile) = self.primary_import_profile() else {
            return Err(Error::new(
                FailureCode::Internal,
                format!(
                    "{} is detect-only: no writable MCP config declared",
                    self.label
                ),
            ));
        };
        let object = as_object(name, value)?;
        let supported = profile
            .supported_fields
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>();
        reject_unsupported(&supported, name, object)?;

        if profile.reject_disabled && object.get("enabled") == Some(&Value::Bool(false)) {
            return Err(Error::new(
                FailureCode::Internal,
                format!("Service {name} is disabled in {}", self.label),
            ));
        }

        if let Some(type_map) = &profile.type_map {
            if let Some(kind) = object.get("type").and_then(Value::as_str) {
                let Some(required) = type_map.get(kind) else {
                    return Err(Error::new(
                        FailureCode::Internal,
                        format!("Service {name} uses unsupported type: {kind}"),
                    ));
                };
                if !object.contains_key(required.as_str()) {
                    return Err(Error::new(
                        FailureCode::Internal,
                        format!("{kind} service {name} is missing {required}"),
                    ));
                }
            }
        }

        let (command, args) = self.extract_command(profile, name, object)?;
        let env_key = profile.env_key.as_deref().unwrap_or("env");
        let env = string_map(object.get(env_key), name, env_key)?;
        build_service(name, object, command, args, env)
    }

    /// The primary locator's document candidates, tilde-unexpanded. Empty for
    /// detect-only manifests, which do not declare a writable document.
    fn writable_paths(&self) -> Vec<PathBuf> {
        let Some(document) = self.primary_document() else {
            return Vec::new();
        };
        Self::platform_paths(
            &document.candidates,
            &document.candidates_macos,
            &document.candidates_linux,
            &document.candidates_windows,
        )
    }

    fn document_sections(&self) -> &[DocumentSection] {
        &self.manifest.documents
    }

    fn primary_document_index(&self) -> Option<usize> {
        self.primary.map(|(di, _)| di)
    }

    fn allows_create_file(&self) -> bool {
        self.primary_locator()
            .is_some_and(|locator| locator.create_file)
    }

    fn allows_create_container(&self) -> bool {
        self.primary_locator()
            .is_some_and(|locator| locator.create_container)
    }

    /// Detection evidence files, from `[discover]`.
    fn discover_config_paths(&self) -> Vec<PathBuf> {
        let d = &self.manifest.discover;
        Self::platform_paths(
            &d.config_paths,
            &d.config_paths_macos,
            &d.config_paths_linux,
            &d.config_paths_windows,
        )
    }

    fn config_dirs(&self) -> Vec<PathBuf> {
        let d = &self.manifest.discover;
        Self::platform_paths(
            &d.config_dirs,
            &d.config_dirs_macos,
            &d.config_dirs_linux,
            &d.config_dirs_windows,
        )
    }

    fn cli_commands(&self) -> &'static [&'static str] {
        self.cli_commands
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Synthetic manifest bodies; the real market lives in mcpstore-plugin,
    // never in this repo.
    const JSON_AGENT: &str = r#"
[plugin]
id = "alpha"
label = "Alpha"
spec_version = 4
plugin_version = "1.0.0"

[[documents]]
id = "user"
format = "json"
candidates = ["~/alpha.json"]

  [[documents.locators]]
  id = "user"
  table = ["mcpServers"]
  scope = "user"
  create_file = true
  create_container = true
  import_profile = "default"
  gateway_profile = "default"

[import_profiles.default]
supported_fields = ["command", "url"]

[gateway_profiles.default]
url_key = "url"
extra = { type = "http" }

[discover]
config_paths = ["~/.evidence/alpha.json"]
"#;

    const TOML_AGENT: &str = r#"
[plugin]
id = "beta"
label = "Beta"
spec_version = 4
plugin_version = "1.0.0"

[[documents]]
id = "user"
format = "toml"
candidates = ["~/.beta/config.toml"]

  [[documents.locators]]
  id = "user"
  table = ["mcp_servers"]
  scope = "user"
  create_file = true
  create_container = true
  import_profile = "default"

[import_profiles.default]
supported_fields = ["command", "url"]

[discover]
config_paths = ["~/.evidence/beta.toml"]
cli_commands = ["beta-cli"]
"#;

    const DETECT_ONLY: &str = r#"
[plugin]
id = "gamma"
label = "Gamma"
spec_version = 4
plugin_version = "1.0.0"

[discover]
config_paths = ["~/.evidence/gamma.json"]
config_dirs = ["~/.gamma"]
"#;

    /// Claude-shaped: one writable user table plus a workspace document; the
    /// per-project tables in the same file are left to the host scan.
    const SCAN_AGENT: &str = r#"
[plugin]
id = "scoped"
label = "Scoped"
spec_version = 4
plugin_version = "1.0.0"

[[documents]]
id = "user_state"
format = "json"
candidates = ["~/.claude.json"]

  [[documents.locators]]
  id = "user"
  table = ["mcpServers"]
  scope = "user"
  create_file = true
  create_container = true
  import_profile = "default"
  gateway_profile = "default"

[[documents]]
id = "shared"
format = "json"
workspace_file = ".mcp.json"

  [[documents.locators]]
  id = "shared"
  table = ["mcpServers"]
  scope = "project_shared"

[import_profiles.default]
supported_fields = ["type", "command", "args", "env", "url", "headers"]

[gateway_profiles.default]
url_key = "url"
extra = { type = "http" }

[discover]
config_paths = ["~/.claude.json"]
"#;

    #[test]
    fn parses_json_toml_and_detect_only_manifests() {
        let alpha = ManifestSetup::from_toml(JSON_AGENT).unwrap();
        assert_eq!(alpha.id(), "alpha");
        assert_eq!(alpha.label(), "Alpha");
        // Writable paths come from the primary locator's document; detection
        // evidence from [discover].
        assert_eq!(alpha.writable_paths(), vec![PathBuf::from("~/alpha.json")]);
        assert_eq!(
            alpha.discover_config_paths(),
            vec![PathBuf::from("~/.evidence/alpha.json")]
        );
        assert_eq!(
            alpha.entry_value("http://g/mcp").unwrap(),
            serde_json::json!({"url": "http://g/mcp", "type": "http"})
        );

        let beta = ManifestSetup::from_toml(TOML_AGENT).unwrap();
        assert_eq!(beta.format(), ConfigFormat::Toml);
        assert_eq!(beta.servers_key(), "mcp_servers");
        assert_eq!(beta.cli_commands(), &["beta-cli"]);
        // No gateway profile: no remote support.
        assert!(beta.entry_value("http://g/mcp").is_err());

        let gamma = ManifestSetup::from_toml(DETECT_ONLY).unwrap();
        assert!(gamma.writable_paths().is_empty());
        assert!(gamma.document_sections().is_empty());
        assert_eq!(
            gamma.discover_config_paths(),
            vec![PathBuf::from("~/.evidence/gamma.json")]
        );
        assert!(gamma
            .import_service("a", &serde_json::json!({"command": "node"}))
            .is_err());
        assert!(gamma.entry_value("http://g/mcp").is_err());
        // Detect-only: no import profile → no entry schema.
        assert!(gamma.entry_schema().is_none());
    }

    #[test]
    fn entry_schema_reports_manifest_shape_rules() {
        // Alpha: plain string commands, url gateway, extra type member.
        let alpha = ManifestSetup::from_toml(JSON_AGENT).unwrap();
        let schema = alpha.entry_schema().expect("alpha declares an import profile");
        assert_eq!(schema.command_shape, CommandShape::String);
        assert_eq!(schema.env_key, "env");
        assert_eq!(schema.gateway_url_key.as_deref(), Some("url"));
        assert_eq!(
            schema.gateway_extra.get("type").and_then(Value::as_str),
            Some("http")
        );
        assert!(schema.type_map.is_empty());
        // It round-trips to JSON for the panel.
        let wire = serde_json::to_value(&schema).unwrap();
        assert_eq!(wire["command_shape"], "string");
        assert_eq!(wire["gateway_url_key"], "url");
    }

    #[test]
    fn scan_manifest_parses_with_user_primary() {
        let setup = ManifestSetup::from_toml(SCAN_AGENT).unwrap();
        assert_eq!(setup.servers_key(), "mcpServers");
        assert_eq!(setup.format(), ConfigFormat::Json);
        assert_eq!(
            setup.writable_paths(),
            vec![PathBuf::from("~/.claude.json")]
        );
        assert_eq!(setup.document_sections().len(), 2);
        assert_eq!(setup.primary_document_index(), Some(0));
        assert_eq!(
            setup.document_sections()[1].workspace_file.as_deref(),
            Some(".mcp.json")
        );
    }

    #[test]
    fn v2_manifests_are_rejected() {
        // Spec 2 top-level sections are unknown fields in spec 4.
        let v2 = r#"
[plugin]
id = "old"
label = "Old"
spec_version = 2
plugin_version = "1.0.0"

[config]
format = "json"
servers_key = "mcpServers"
supported_fields = ["command"]

[discover]
config_paths = ["~/old.json"]
"#;
        let err = ManifestSetup::from_toml(v2).unwrap_err();
        assert!(err.to_string().contains("unknown field"), "{err}");

        // Even without v2 sections, the version itself is refused.
        let version_only = DETECT_ONLY.replace("spec_version = 4", "spec_version = 2");
        let err = ManifestSetup::from_toml(&version_only).unwrap_err();
        assert!(err.to_string().contains("spec_version 2"), "{err}");
        assert!(err.to_string().contains("want 4"), "{err}");

        // A v3 manifest is equally foreign: the version itself is refused.
        let v3 = DETECT_ONLY.replace("spec_version = 4", "spec_version = 3");
        let err = ManifestSetup::from_toml(&v3).unwrap_err();
        assert!(err.to_string().contains("spec_version 3"), "{err}");
        assert!(err.to_string().contains("want 4"), "{err}");
    }

    #[test]
    fn unknown_fields_are_rejected() {
        let err = ManifestSetup::from_toml(&JSON_AGENT.replace(
            "plugin_version = \"1.0.0\"",
            "plugin_version = \"1.0.0\"\ntypo_field = true",
        ))
        .unwrap_err();
        assert!(err.to_string().contains("unknown field"), "{err}");
    }

    #[test]
    fn plugin_version_must_be_semver_triplet() {
        let source = |version: &str| JSON_AGENT.replace("1.0.0\"", &format!("{version}\""));
        let err = ManifestSetup::from_toml(&source("1.0")).unwrap_err();
        assert!(err.to_string().contains("plugin_version"), "{err}");
        let err = ManifestSetup::from_toml(&source("1.0.0.0")).unwrap_err();
        assert!(err.to_string().contains("plugin_version"), "{err}");
        let setup = ManifestSetup::from_toml(&source("1.2.10")).unwrap();
        assert_eq!(setup.manifest.plugin.plugin_version, "1.2.10");
    }

    #[test]
    fn icon_requires_provenance() {
        let with_icon = JSON_AGENT.replace(
            "plugin_version = \"1.0.0\"",
            "plugin_version = \"1.0.0\"\nicon = \"icon.svg\"",
        );
        let err = ManifestSetup::from_toml(&with_icon).unwrap_err();
        assert!(err.to_string().contains("icon"), "{err}");

        let paired = JSON_AGENT.replace(
            "plugin_version = \"1.0.0\"",
            "plugin_version = \"1.0.0\"\nicon = \"icon.svg\"\nicon_source = \"https://example.com/brand\"",
        );
        let setup = ManifestSetup::from_toml(&paired).unwrap();
        assert_eq!(setup.icon_file(), Some("icon.svg"));
    }

    #[test]
    fn discover_must_not_be_empty() {
        let source = JSON_AGENT.replace(
            "[discover]\nconfig_paths = [\"~/.evidence/alpha.json\"]",
            "[discover]",
        );
        let err = ManifestSetup::from_toml(&source).unwrap_err();
        assert!(err.to_string().contains("[discover]"), "{err}");
    }

    #[test]
    fn documents_need_candidates_or_workspace_file() {
        let source = JSON_AGENT.replace("candidates = [\"~/alpha.json\"]\n", "");
        let err = ManifestSetup::from_toml(&source).unwrap_err();
        assert!(
            err.to_string().contains("candidates or a workspace_file"),
            "{err}"
        );

        let both = JSON_AGENT.replace(
            "candidates = [\"~/alpha.json\"]",
            "candidates = [\"~/alpha.json\"]\nworkspace_file = \".mcp.json\"",
        );
        let err = ManifestSetup::from_toml(&both).unwrap_err();
        assert!(
            err.to_string().contains("exclusive with candidates"),
            "{err}"
        );
    }

    #[test]
    fn locator_references_must_resolve() {
        let dangling =
            JSON_AGENT.replace("import_profile = \"default\"", "import_profile = \"nope\"");
        let err = ManifestSetup::from_toml(&dangling).unwrap_err();
        assert!(err.to_string().contains("unknown import_profile"), "{err}");

        let dangling_gateway = JSON_AGENT.replace(
            "gateway_profile = \"default\"",
            "gateway_profile = \"nope\"",
        );
        let err = ManifestSetup::from_toml(&dangling_gateway).unwrap_err();
        assert!(err.to_string().contains("unknown gateway_profile"), "{err}");
    }

    #[test]
    fn locator_scope_contracts_are_enforced() {
        // project_local is host-discovered in v4; declaring it is an error.
        let declared_local = SCAN_AGENT.replace(
            "  id = \"user\"\n  table = [\"mcpServers\"]\n  scope = \"user\"",
            "  id = \"user\"\n  table = [\"mcpServers\"]\n  scope = \"project_local\"",
        );
        let err = ManifestSetup::from_toml(&declared_local).unwrap_err();
        assert!(err.to_string().contains("discovered by the host scan"), "{err}");

        let shared_without_workspace = SCAN_AGENT.replace(
            "workspace_file = \".mcp.json\"",
            "candidates = [\"~/shared.json\"]",
        );
        let err = ManifestSetup::from_toml(&shared_without_workspace).unwrap_err();
        assert!(err.to_string().contains("project_shared"), "{err}");
    }

    #[test]
    fn gateway_extra_must_not_repeat_url_key() {
        let source = JSON_AGENT.replace(
            "url_key = \"url\"\nextra = { type = \"http\" }",
            "url_key = \"url\"\nextra = { type = \"http\", url = \"x\" }",
        );
        let err = ManifestSetup::from_toml(&source).unwrap_err();
        assert!(err.to_string().contains("repeats url_key"), "{err}");
    }

    #[test]
    fn type_map_rejects_unknown_values_and_missing_fields() {
        let source = r#"
[plugin]
id = "x"
label = "X"
spec_version = 4
plugin_version = "1.0.0"

[[documents]]
id = "user"
format = "json"
candidates = ["~/x.json"]

  [[documents.locators]]
  id = "user"
  table = ["mcpServers"]
  scope = "user"
  create_file = true
  create_container = true
  import_profile = "default"

[import_profiles.default]
supported_fields = ["type", "command", "url"]

[import_profiles.default.type_map]
stdio = "command"
http = "url"

[discover]
config_paths = ["~/x.json"]
"#;
        let setup = ManifestSetup::from_toml(source).unwrap();

        let good = setup
            .import_service(
                "a",
                &serde_json::json!({"type": "stdio", "command": "node"}),
            )
            .unwrap();
        assert_eq!(good.command.as_deref(), Some("node"));

        let unknown = setup
            .import_service(
                "b",
                &serde_json::json!({"type": "sse", "url": "http://x/mcp"}),
            )
            .unwrap_err();
        assert!(
            unknown.to_string().contains("unsupported type"),
            "{unknown}"
        );

        let missing = setup
            .import_service("c", &serde_json::json!({"type": "http"}))
            .unwrap_err();
        assert!(missing.to_string().contains("missing url"), "{missing}");

        let no_type = setup
            .import_service("d", &serde_json::json!({"command": "node"}))
            .unwrap();
        assert_eq!(no_type.command.as_deref(), Some("node"));
    }

    #[test]
    fn env_key_drives_the_environment_lookup() {
        let source = r#"
[plugin]
id = "x"
label = "X"
spec_version = 4
plugin_version = "1.0.0"

[[documents]]
id = "user"
format = "json"
candidates = ["~/x.json"]

  [[documents.locators]]
  id = "user"
  table = ["mcpServers"]
  scope = "user"
  create_file = true
  create_container = true
  import_profile = "default"

[import_profiles.default]
supported_fields = ["command", "environment"]
env_key = "environment"

[discover]
config_paths = ["~/x.json"]
"#;
        let setup = ManifestSetup::from_toml(source).unwrap();
        let service = setup
            .import_service(
                "a",
                &serde_json::json!({"command": "node", "environment": {"T": "1"}}),
            )
            .unwrap();
        assert_eq!(service.env["T"], "1");
    }

    #[test]
    fn array_command_splits_executable() {
        let source = r#"
[plugin]
id = "x"
label = "X"
spec_version = 4
plugin_version = "1.0.0"

[[documents]]
id = "user"
format = "json"
candidates = ["~/x.json"]

  [[documents.locators]]
  id = "user"
  table = ["mcpServers"]
  scope = "user"
  create_file = true
  create_container = true
  import_profile = "default"

[import_profiles.default]
supported_fields = ["command"]
command_shape = "array"

[discover]
config_paths = ["~/x.json"]
"#;
        let setup = ManifestSetup::from_toml(source).unwrap();
        let service = setup
            .import_service("a", &serde_json::json!({"command": ["node", "server.js"]}))
            .unwrap();
        assert_eq!(service.command.as_deref(), Some("node"));
        assert_eq!(service.args, ["server.js"]);

        let empty = setup
            .import_service("b", &serde_json::json!({"command": []}))
            .unwrap_err();
        assert!(empty.to_string().contains("cannot be empty"), "{empty}");
    }

    #[test]
    fn gateway_extra_flows_into_recommended_entries() {
        let extra = ManifestSetup::from_toml(&JSON_AGENT.replace(
            "extra = { type = \"http\" }",
            "extra = { type = \"remote\", enabled = true }",
        ))
        .unwrap();
        assert_eq!(
            extra.entry_value("http://g/mcp").unwrap(),
            serde_json::json!({"url": "http://g/mcp", "type": "remote", "enabled": true})
        );
    }

    #[test]
    fn reject_disabled_refuses_enabled_false() {
        let source = r#"
[plugin]
id = "x"
label = "X"
spec_version = 4
plugin_version = "1.0.0"

[[documents]]
id = "user"
format = "json"
candidates = ["~/x.json"]

  [[documents.locators]]
  id = "user"
  table = ["mcpServers"]
  scope = "user"
  create_file = true
  create_container = true
  import_profile = "default"

[import_profiles.default]
supported_fields = ["command", "enabled"]
reject_disabled = true

[discover]
config_paths = ["~/x.json"]
"#;
        let setup = ManifestSetup::from_toml(source).unwrap();
        let err = setup
            .import_service(
                "a",
                &serde_json::json!({"command": "node", "enabled": false}),
            )
            .unwrap_err();
        assert!(err.to_string().contains("disabled"), "{err}");
    }
}
