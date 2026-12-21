use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use super::app_validation::validate_app_config;
use super::examples::example_services;
use super::flatten::flatten_config_value;
use super::resolver;
use super::{AppConfig, ConfigError, KvConfig, McpConfig, Result};

pub struct ConfigManager {
    mcp_path: PathBuf,
    app_config_path: PathBuf,
    /// Serializes every read-modify-write of mcp.json: a scoped check must
    /// not be interleaved with another writer's whole-config save, or the
    /// stale writer resurrects what the newer one just wrote (the file is
    /// the binding identity's second durable surface).
    file_io: std::sync::Mutex<()>,
}

impl ConfigManager {
    pub fn new() -> Self {
        let mcp_path = resolver::resolve_mcp_config_path();
        Self {
            // Default app config is fixed under the user data dir (device state),
            // not colocated with mcp.json — only explicit with_path() colocates.
            app_config_path: resolver::app_config_path(),
            mcp_path,
            file_io: std::sync::Mutex::new(()),
        }
    }

    pub fn with_path(path: impl AsRef<Path>) -> Self {
        let mcp_path = path.as_ref().to_path_buf();
        Self {
            app_config_path: resolver::app_config_path_for_mcp_path(&mcp_path),
            mcp_path,
            file_io: std::sync::Mutex::new(()),
        }
    }

    pub fn path(&self) -> &Path {
        self.mcp_path()
    }

    pub fn mcp_path(&self) -> &Path {
        &self.mcp_path
    }

    pub fn app_config_path(&self) -> &Path {
        &self.app_config_path
    }

    pub fn exists(&self) -> bool {
        self.mcp_path.exists()
    }

    pub fn app_config_exists(&self) -> bool {
        self.app_config_path.exists()
    }

    fn load_unlocked(&self) -> Result<McpConfig> {
        if !self.mcp_path.exists() {
            return Err(ConfigError::NotFound(self.mcp_path.clone()));
        }
        let content = std::fs::read_to_string(&self.mcp_path)?;
        let config: McpConfig = serde_json::from_str(&content)?;
        config.validate_structure().map_err(ConfigError::Invalid)?;
        Ok(config)
    }

    pub fn load(&self) -> Result<McpConfig> {
        let _guard = self.file_io.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        self.load_unlocked()
    }

    pub fn load_or_empty(&self) -> Result<McpConfig> {
        let _guard = self.file_io.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        match self.load_unlocked() {
            Ok(config) => Ok(config),
            Err(ConfigError::NotFound(_)) => Ok(McpConfig::default()),
            Err(error) => Err(error),
        }
    }

    fn save_unlocked(&self, config: &McpConfig) -> Result<()> {
        config.validate_structure().map_err(ConfigError::Invalid)?;
        let mut config = config.clone();
        for server in config.mcp_servers.values_mut() {
            server.ensure_native_scopes();
        }
        if let Some(parent) = self.mcp_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let content = serde_json::to_string_pretty(&config)?;
        std::fs::write(&self.mcp_path, content)?;
        Ok(())
    }

    pub fn save(&self, config: &McpConfig) -> Result<()> {
        let _guard = self.file_io.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        self.save_unlocked(config)
    }

    /// Atomically remove one scope's descriptor from mcp.json ONLY while the
    /// file still holds exactly `deleted_generation` for it. The check and
    /// the write share the file lock with every other writer, so a rebuild
    /// that landed this binding's newer generation between the unbind's
    /// fence and its file sync can never be clobbered by the stale
    /// whole-config save; the rebuild's entry simply wins and this writer
    /// removes nothing. `Ok(false)` = the file is not ours to write.
    pub fn save_scope_removal_if_generation_matches(
        &self,
        service_name: &str,
        scope: &crate::identity::ScopeRef,
        deleted_generation: u64,
    ) -> Result<bool> {
        let _guard = self.file_io.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut config = match self.load_unlocked() {
            Ok(config) => config,
            // The seed file vanished: nothing is ours to remove.
            Err(ConfigError::NotFound(_)) => return Ok(false),
            Err(error) => return Err(error),
        };
        let Some(entry) = config.mcp_servers.get_mut(service_name) else {
            return Ok(false);
        };
        let Some(extension) = entry.mcpstore.as_mut() else {
            return Ok(false);
        };
        let holder = match scope {
            crate::identity::ScopeRef::Store => extension.scopes.store.as_mut(),
            crate::identity::ScopeRef::Agent { agent_id } => {
                extension.scopes.agents.get_mut(agent_id)
            }
        };
        let Some(descriptor) = holder else {
            return Ok(false);
        };
        if descriptor.generation != deleted_generation {
            return Ok(false);
        }
        match scope {
            crate::identity::ScopeRef::Store => extension.scopes.store = None,
            crate::identity::ScopeRef::Agent { agent_id } => {
                extension.scopes.agents.remove(agent_id);
            }
        }
        self.save_unlocked(&config)?;
        Ok(true)
    }

    pub fn load_app_config(&self) -> Result<AppConfig> {
        if !self.app_config_path.exists() {
            return Err(ConfigError::NotFound(self.app_config_path.clone()));
        }
        let content = std::fs::read_to_string(&self.app_config_path)?;
        let mut raw: toml::Value = toml::from_str(&content)?;
        migrate_diagnostics_raw(&mut raw)?;
        // Hard cut: [cache] was renamed to [kv]. AppConfig deliberately tolerates
        // foreign sections (carry_over_foreign_sections), so serde alone would
        // silently ignore the old name — reject it loudly instead.
        if raw.get("cache").is_some() {
            return Err(ConfigError::Invalid(
                "config section [cache] was renamed to [kv]; rename the section in your config file"
                    .to_string(),
            ));
        }
        let config: AppConfig = raw.try_into()?;
        validate_app_config(&config)?;
        Ok(config)
    }

    pub fn load_app_config_or_default(&self) -> Result<AppConfig> {
        match self.load_app_config() {
            Ok(config) => Ok(config),
            Err(ConfigError::NotFound(_)) => Ok(AppConfig::default()),
            Err(err) => Err(err),
        }
    }

    pub fn save_app_config(&self, config: &AppConfig) -> Result<()> {
        validate_app_config(config)?;

        // Compute sparse representation: only write fields that differ from defaults
        let sparse_value =
            self.carry_over_foreign_sections(super::sparse::diff_from_default(config)?)?;

        if let Some(parent) = self.app_config_path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        // Serialize sparse value as TOML
        let toml_value: toml::Value = serde_json::from_value(sparse_value)?;
        let content = toml::to_string_pretty(&toml_value)?;

        // Flush must be atomic (temp file + rename) so a mid-write crash can't corrupt the config file.
        let tmp = self.app_config_path.with_extension("toml.tmp");
        std::fs::write(&tmp, content)?;
        std::fs::rename(&tmp, &self.app_config_path)?;
        Ok(())
    }

    /// A save rewrites the sections AppConfig owns; top-level sections the
    /// schema no longer knows (e.g. a `[ui]` pending panel-settings migration)
    /// are carried over untouched instead of being silently dropped. Known
    /// sections are replaced wholesale, so reverting a field to its default
    /// still disappears from the file.
    fn carry_over_foreign_sections(&self, sparse: Value) -> Result<Value> {
        let known_keys: std::collections::HashSet<String> =
            serde_json::to_value(AppConfig::default())?
                .as_object()
                .map(|object| object.keys().cloned().collect())
                .unwrap_or_default();
        let mut merged = sparse.as_object().cloned().unwrap_or_default();
        if self.app_config_path.exists() {
            let raw = self.load_raw_app_config_value()?;
            if let Some(raw_object) = raw.as_object() {
                for (key, value) in raw_object {
                    if !known_keys.contains(key) && !merged.contains_key(key) {
                        merged.insert(key.clone(), value.clone());
                    }
                }
            }
        }
        Ok(Value::Object(merged))
    }

    pub fn default_app_config_toml(&self) -> Result<String> {
        toml::to_string_pretty(&AppConfig::default()).map_err(Into::into)
    }

    pub fn load_raw_app_config_value(&self) -> Result<Value> {
        if !self.app_config_path.exists() {
            return Ok(Value::Object(Map::new()));
        }
        let content = std::fs::read_to_string(&self.app_config_path)?;
        let value: toml::Value = toml::from_str(&content)?;
        serde_json::to_value(value).map_err(Into::into)
    }

    pub fn flatten_raw_app_config(&self) -> Result<HashMap<String, Value>> {
        let value = self.load_raw_app_config_value()?;
        Ok(flatten_config_value(&value))
    }

    pub fn validate(&self) -> Result<()> {
        let config = self.load()?;
        config.validate_structure().map_err(ConfigError::Invalid)?;
        self.validate_app_config()?;
        Ok(())
    }

    pub fn validate_app_config(&self) -> Result<()> {
        self.load_app_config_or_default().map(|_| ())
    }

    pub fn init(&self, with_examples: bool, redis_url: Option<String>) -> Result<()> {
        let mut config = McpConfig::default();
        let mut app_config = AppConfig::default();
        if let Some(redis_url) = redis_url {
            app_config.kv = KvConfig {
                store: "redis".to_string(),
                config: serde_json::json!({"url": redis_url}),
                namespace: "mcpstore".to_string(),
            };
        }
        if with_examples {
            config.mcp_servers.extend(example_services());
        }
        self.save(&config)?;
        self.save_app_config(&app_config)
    }

    pub fn add_examples(&self) -> Result<usize> {
        let mut config = self.load_or_empty()?;
        let mut added = 0usize;

        for (name, service) in example_services() {
            if config.mcp_servers.contains_key(&name) {
                continue;
            }
            config.mcp_servers.insert(name, service);
            added += 1;
        }

        self.save(&config)?;
        Ok(added)
    }
}

impl Default for ConfigManager {
    fn default() -> Self {
        Self::new()
    }
}

fn migrate_diagnostics_raw(raw: &mut toml::Value) -> Result<()> {
    let Some(diagnostics) = raw
        .get_mut("diagnostics")
        .and_then(toml::Value::as_table_mut)
    else {
        return Ok(());
    };

    let legacy_enabled = diagnostics
        .get("enabled")
        .map(|value| {
            value.as_bool().ok_or_else(|| {
                ConfigError::Invalid("diagnostics.enabled must be a boolean".to_string())
            })
        })
        .transpose()?;
    let runtime_log = diagnostics
        .get_mut("runtime_log")
        .and_then(toml::Value::as_table_mut);
    let runtime_enabled = runtime_log
        .as_ref()
        .and_then(|table| table.get("enabled"))
        .map(|value| {
            value.as_bool().ok_or_else(|| {
                ConfigError::Invalid(
                    "diagnostics.runtime_log.enabled must be a boolean".to_string(),
                )
            })
        })
        .transpose()?;

    let has_new_channel = diagnostics.keys().any(|key| {
        matches!(
            key.as_str(),
            "requests"
                | "gateway_calls"
                | "frames"
                | "event_history"
                | "stdio_stderr"
                | "daemon_output"
        )
    });
    if !has_new_channel && (legacy_enabled.is_some() || runtime_enabled.is_some()) {
        let enabled = legacy_enabled.unwrap_or(true) && runtime_enabled.unwrap_or(true);
        let runtime_log = diagnostics
            .entry("runtime_log")
            .or_insert_with(|| toml::Value::Table(toml::map::Map::new()));
        let table = runtime_log.as_table_mut().ok_or_else(|| {
            ConfigError::Invalid("diagnostics.runtime_log must be a table".to_string())
        })?;
        table.insert("enabled".to_string(), toml::Value::Boolean(enabled));
    }
    diagnostics.remove("enabled");
    Ok(())
}
