//! Manifest-based client setup: a declarative `plugin.toml` drives everything
//! the store needs to detect, inspect, import, and wire one coding client.
//! No per-client Rust code: adding a client is adding a manifest.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::agents::{as_object, build_service, reject_unsupported, ClientSetup};
use crate::client_config::{string_map, ConfigFormat};
use crate::{Error, FailureCode, Result, ServerConfig};

/// Plugin manifest parsed from `plugin.toml`, protocol version 2.
///
/// The two path roles are distinct: `[discover]` is recognition evidence
/// (where this client leaves traces — it may match files nobody can write),
/// while `[config]` declares the MCP document the engine may actually read
/// and write. A manifest without `[config]` is detect-only: the client shows
/// up in listings but cannot be imported or wired.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginManifest {
    pub plugin: PluginMetadata,
    #[serde(default)]
    pub config: Option<ConfigSection>,
    #[serde(default)]
    pub gateway: Option<GatewaySection>,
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

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigSection {
    /// The MCP document(s) the engine may read and write, in priority order
    /// (`~` expanded). Detection uses `[discover]`; these paths are only for
    /// import and wiring. Defaulted so an empty (or old, spec-1) section
    /// reaches the explicit validations rather than failing deserialization.
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default)]
    pub paths_macos: Vec<String>,
    #[serde(default)]
    pub paths_linux: Vec<String>,
    #[serde(default)]
    pub paths_windows: Vec<String>,
    pub format: String, // "json" | "toml"
    pub servers_key: String,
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

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CommandShape {
    #[default]
    String,
    Array,
}

/// Explicit gateway capability: how a remote entry is written into the
/// client's document. Requires `[config]` — a gateway entry goes into the
/// writable document, so declaring one without it is a manifest error.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GatewaySection {
    #[serde(default = "default_url_key")]
    pub url_key: String,
    #[serde(default)]
    pub extra: HashMap<String, Value>,
    #[serde(default = "default_supports_remote")]
    pub supports_remote: bool,
}

fn default_url_key() -> String {
    "url".to_string()
}

fn default_supports_remote() -> bool {
    true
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
        if manifest.plugin.spec_version != 2 {
            return Err(Error::new(
                FailureCode::Internal,
                format!(
                    "plugin {id}: unsupported spec_version {}, want 2",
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
        if manifest.gateway.is_some() && manifest.config.is_none() {
            return Err(Error::new(
                FailureCode::Internal,
                format!("plugin {id}: [gateway] requires a [config] section"),
            ));
        }
        if let Some(config) = &manifest.config {
            match config.format.as_str() {
                "json" | "toml" => {}
                other => {
                    return Err(Error::new(
                        FailureCode::Internal,
                        format!("plugin {id}: unknown config format {other:?}"),
                    ))
                }
            }
            if let Some(type_map) = &config.type_map {
                for (value, field) in type_map {
                    if field != "command" && field != "url" {
                        return Err(Error::new(
                            FailureCode::Internal,
                            format!(
                                "plugin {id}: type_map {value:?} must map to \"command\" or \"url\""
                            ),
                        ));
                    }
                }
            }
            if config.paths.is_empty()
                && config.paths_macos.is_empty()
                && config.paths_linux.is_empty()
                && config.paths_windows.is_empty()
            {
                return Err(Error::new(
                    FailureCode::Internal,
                    format!("plugin {id}: [config] must declare at least one writable path"),
                ));
            }
        }
        let discover = &manifest.discover;
        if discover.config_paths.is_empty()
            && discover.config_paths_macos.is_empty()
            && discover.config_paths_linux.is_empty()
            && discover.config_paths_windows.is_empty()
            && discover.config_dirs.is_empty()
            && discover.config_dirs_macos.is_empty()
            && discover.config_dirs_linux.is_empty()
            && discover.config_dirs_windows.is_empty()
            && discover.cli_commands.is_empty()
        {
            return Err(Error::new(
                FailureCode::Internal,
                format!(
                    "plugin {id}: [discover] must list config_paths, config_dirs, or cli_commands"
                ),
            ));
        }

        let empty: &[String] = &[];
        Ok(Self {
            id: leak_str(id),
            label: leak_str(&manifest.plugin.label),
            servers_key: leak_str(
                manifest
                    .config
                    .as_ref()
                    .map(|config| config.servers_key.as_str())
                    .unwrap_or_default(),
            ),
            supported_fields: leak_strs(
                manifest
                    .config
                    .as_ref()
                    .map(|config| config.supported_fields.as_slice())
                    .unwrap_or(empty),
            ),
            cli_commands: leak_strs(&discover.cli_commands),
            manifest,
        })
    }

    fn config(&self) -> &ConfigSection {
        self.manifest
            .config
            .as_ref()
            .expect("detect-only manifests never import or extract commands")
    }

    fn env_key(&self) -> &str {
        self.manifest
            .config
            .as_ref()
            .and_then(|config| config.env_key.as_deref())
            .unwrap_or("env")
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
    fn platform_paths(
        base: &[String],
        macos: &[String],
        linux: &[String],
        windows: &[String],
    ) -> Vec<PathBuf> {
        let paths = if cfg!(target_os = "macos") && !macos.is_empty() {
            macos
        } else if cfg!(target_os = "linux") && !linux.is_empty() {
            linux
        } else if cfg!(target_os = "windows") && !windows.is_empty() {
            windows
        } else {
            base
        };
        paths.iter().map(PathBuf::from).collect()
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
        name: &str,
        object: &Map<String, Value>,
    ) -> Result<(Option<String>, Vec<String>)> {
        match object.get("command") {
            None => Ok((None, Vec::new())),
            Some(value) => match self.config().command_shape {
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

impl ClientSetup for ManifestSetup {
    fn id(&self) -> &'static str {
        self.id
    }

    fn label(&self) -> &'static str {
        self.label
    }

    fn format(&self) -> ConfigFormat {
        match self
            .manifest
            .config
            .as_ref()
            .map(|config| config.format.as_str())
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

    fn entry_value(&self, url: &str) -> Result<Value> {
        let Some(gateway) = &self.manifest.gateway else {
            return Err(Error::new(
                FailureCode::Internal,
                format!("{} does not support remote MCP servers", self.label),
            ));
        };
        if !gateway.supports_remote {
            return Err(Error::new(
                FailureCode::Internal,
                format!("{} does not support remote MCP servers", self.label),
            ));
        }
        let mut entry = Map::new();
        entry.insert(gateway.url_key.clone(), json!(url));
        for (key, value) in &gateway.extra {
            entry.insert(key.clone(), value.clone());
        }
        Ok(Value::Object(entry))
    }

    fn import_service(&self, name: &str, value: &Value) -> Result<ServerConfig> {
        let Some(config) = &self.manifest.config else {
            return Err(Error::new(
                FailureCode::Internal,
                format!(
                    "{} is detect-only: no writable MCP config declared",
                    self.label
                ),
            ));
        };
        let object = as_object(name, value)?;
        reject_unsupported(self.supported_fields, name, object)?;

        if config.reject_disabled && object.get("enabled") == Some(&Value::Bool(false)) {
            return Err(Error::new(
                FailureCode::Internal,
                format!("Service {name} is disabled in {}", self.label),
            ));
        }

        if let Some(type_map) = &config.type_map {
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

        let (command, args) = self.extract_command(name, object)?;
        let env = string_map(object.get(self.env_key()), name, self.env_key())?;
        build_service(name, object, command, args, env)
    }

    fn wire_entry(
        &self,
        path: &Path,
        url: &str,
        force: bool,
    ) -> Result<crate::client_wire::EntryWrite> {
        if self.manifest.config.is_none() {
            return Err(Error::new(
                FailureCode::Internal,
                format!(
                    "{} is detect-only: no writable MCP config declared",
                    self.label
                ),
            ));
        }
        match self.format() {
            ConfigFormat::Json => crate::client_wire::wire_json_entry(self, path, url, force),
            ConfigFormat::Toml => crate::client_wire::wire_toml_entry(self, path, url, force),
        }
    }

    /// Writable MCP documents, from `[config]`. Empty for detect-only
    /// manifests — import and wiring then refuse rather than guess.
    fn writable_paths(&self) -> Vec<PathBuf> {
        let Some(config) = &self.manifest.config else {
            return Vec::new();
        };
        Self::platform_paths(
            &config.paths,
            &config.paths_macos,
            &config.paths_linux,
            &config.paths_windows,
        )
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
spec_version = 2
plugin_version = "1.0.0"

[config]
paths = ["~/alpha.json"]
format = "json"
servers_key = "mcpServers"
supported_fields = ["command", "url"]

[gateway]
url_key = "url"
extra = { type = "http" }

[discover]
config_paths = ["~/.evidence/alpha.json"]
"#;

    const TOML_AGENT: &str = r#"
[plugin]
id = "beta"
label = "Beta"
spec_version = 2
plugin_version = "1.0.0"

[config]
paths = ["~/.beta/config.toml"]
format = "toml"
servers_key = "mcp_servers"
supported_fields = ["command", "url"]

[discover]
config_paths = ["~/.evidence/beta.toml"]
cli_commands = ["beta-cli"]
"#;

    const DETECT_ONLY: &str = r#"
[plugin]
id = "gamma"
label = "Gamma"
spec_version = 2
plugin_version = "1.0.0"

[discover]
config_paths = ["~/.evidence/gamma.json"]
config_dirs = ["~/.gamma"]
"#;

    #[test]
    fn parses_json_toml_and_detect_only_manifests() {
        let alpha = ManifestSetup::from_toml(JSON_AGENT).unwrap();
        assert_eq!(alpha.id(), "alpha");
        assert_eq!(alpha.label(), "Alpha");
        // Writable paths come from [config]; detection evidence from [discover].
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

        let gamma = ManifestSetup::from_toml(DETECT_ONLY).unwrap();
        assert!(gamma.writable_paths().is_empty());
        assert_eq!(
            gamma.discover_config_paths(),
            vec![PathBuf::from("~/.evidence/gamma.json")]
        );
        assert!(gamma
            .import_service("a", &serde_json::json!({"command": "node"}))
            .is_err());
        assert!(gamma.entry_value("http://g/mcp").is_err());
        let error = gamma
            .wire_entry(Path::new("/tmp/x.json"), "http://g/mcp", false)
            .unwrap_err();
        assert!(error.to_string().contains("detect-only"), "{error}");
    }

    #[test]
    fn old_protocol_manifests_are_rejected() {
        let v1 = r#"
[plugin]
id = "old"
label = "Old"
spec_version = 1
plugin_version = "1.0.0"

[config]
format = "json"
servers_key = "mcpServers"
supported_fields = ["command"]

[discover]
config_paths = ["~/old.json"]
"#;
        let err = ManifestSetup::from_toml(v1).unwrap_err();
        assert!(err.to_string().contains("spec_version 1"), "{err}");

        // The v1 gateway_entry field name is unknown in spec 2.
        let renamed = JSON_AGENT.replace("[gateway]", "[gateway_entry]");
        let err = ManifestSetup::from_toml(&renamed).unwrap_err();
        assert!(err.to_string().contains("unknown field"), "{err}");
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
    fn gateway_requires_a_config_section() {
        let source = format!("{DETECT_ONLY}\n[gateway]\nurl_key = \"url\"\n");
        let err = ManifestSetup::from_toml(&source).unwrap_err();
        assert!(err.to_string().contains("[gateway] requires"), "{err}");
    }

    #[test]
    fn config_section_requires_a_writable_path() {
        let source = JSON_AGENT.replace("paths = [\"~/alpha.json\"]\n", "");
        let err = ManifestSetup::from_toml(&source).unwrap_err();
        assert!(err.to_string().contains("writable path"), "{err}");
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
    fn type_map_rejects_unknown_values_and_missing_fields() {
        let source = r#"
[plugin]
id = "x"
label = "X"
spec_version = 2
plugin_version = "1.0.0"

[config]
paths = ["~/x.json"]
format = "json"
servers_key = "mcpServers"
supported_fields = ["type", "command", "url"]

[config.type_map]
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
spec_version = 2
plugin_version = "1.0.0"

[config]
paths = ["~/x.json"]
format = "json"
servers_key = "mcpServers"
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
spec_version = 2
plugin_version = "1.0.0"

[config]
paths = ["~/x.json"]
format = "json"
servers_key = "mcpServers"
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
    fn gateway_absent_or_remote_refused() {
        let no_remote = ManifestSetup::from_toml(&TOML_AGENT.replace(
            "[discover]",
            "[gateway]\nsupports_remote = false\n\n[discover]",
        ))
        .unwrap();
        assert!(no_remote.entry_value("http://g/mcp").is_err());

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
spec_version = 2
plugin_version = "1.0.0"

[config]
paths = ["~/x.json"]
format = "json"
servers_key = "mcpServers"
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
