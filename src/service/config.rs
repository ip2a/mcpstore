use serde_json::Value;

use crate::config::McpStoreExtension;
use crate::kv::models::ServiceDefinitionEntity;
use crate::store::prelude::*;

impl MCPStore {
    pub async fn show_config(&self) -> Result<Value> {
        let config = self.show_config_entry().await?;
        project_config(&config, ConfigFormat::Native)
    }

    pub async fn export_instance_config(
        &self,
        instance_id: InstanceId,
        format: ConfigFormat,
    ) -> Result<Value> {
        if format == ConfigFormat::Native {
            return Err(Error::new(
                FailureCode::Internal,
                "Native export is definition-based; use show_config".to_string(),
            ));
        }
        let instance = self
            .instance_from_kv(instance_id)
            .await?
            .ok_or_else(|| Error::new(FailureCode::ServiceNotFound, instance_id.to_string()))?;
        let mut config = crate::config::McpConfig::default();
        let server: ServerConfig = serde_json::from_value(Value::Object(instance.effective_config))
            .map_err(|error| {
                Error::new(
                    FailureCode::Internal,
                    format!(
                        "Effective config for instance {instance_id} cannot be exported: {error}"
                    ),
                )
            })?;
        config.mcp_servers.insert(instance.service_name, server);
        project_config(&config, format)
    }

    pub async fn show_config_entry(&self) -> Result<crate::config::McpConfig> {
        let mut config = crate::config::McpConfig::default();
        for definition in self.definitions_from_kv().await? {
            let server = Self::server_config_from_definition(&definition)?;
            config
                .mcp_servers
                .insert(definition.service_name.clone(), server);
        }
        Ok(config)
    }

    pub async fn show_scope_config(&self, scope: &ScopeRef) -> Result<Value> {
        let mut config = self.show_config_entry().await?;
        config
            .mcp_servers
            .retain(|_, server| server.scopes().descriptor(scope).is_some());
        project_config(&config, ConfigFormat::Native)
    }

    pub async fn show_session_config(&self, session_key: &str) -> Result<Value> {
        let session = self.get_session(session_key).await?.ok_or_else(|| {
            Error::new(
                FailureCode::SessionNotFound,
                format!("session not found: session_key={session_key}"),
            )
        })?;
        let scope = match session.scope {
            crate::kv::models::SessionScope::Store => ScopeRef::Store,
            crate::kv::models::SessionScope::Agent => ScopeRef::Agent {
                agent_id: session.agent_id.ok_or_else(|| {
                    Error::new(
                        FailureCode::Internal,
                        format!("Agent-scoped session is missing agent_id: {session_key}"),
                    )
                })?,
            },
        };
        self.show_scope_config(&scope).await
    }

    pub async fn load_from_config(&self) -> Result<()> {
        // Unified model: kv is the source of truth. The control panel reads the seed once at startup (mcp.json wins at boot),
        // writes made while we were down are replayed via unconsumed service_events; afterwards the file serves only
        // as the post-consume flush target. The data panel has no seed, no subscription — it hydrates the read view
        // once and keeps it eventual-consistent via the reconcile loop; queries never rebuild memory.
        if !matches!(
            self.kernel.runtime.panel_role,
            crate::store::PanelRole::ControlPanel
        ) {
            self.load_from_db().await?;
            self.spawn_registry_reconcile_from_ref();
            // A verdict parked by a runtime that died before its state write
            // landed is picked up at hydration, by attribution — after the
            // registry exists, before anything decides from the state.
            if let Err(error) = self.backfill_pending_connect_verdicts().await {
                tracing::warn!("pending connect-verdict backfill failed: {error}");
            }
            return Ok(());
        }

        let seeded = self.seed_from_config_file().await?;
        if !seeded {
            self.load_from_db().await?;
        }
        self.spawn_service_event_feed_from_ref();
        self.spawn_tool_call_request_feed_from_ref();
        self.spawn_registry_reconcile_from_ref();
        // Same recovery point on the control panel — and critically BEFORE
        // the resume below: the resume must decide from the state the
        // parked verdict already landed into, never reconnect over an
        // unrecorded failure.
        if let Err(error) = self.backfill_pending_connect_verdicts().await {
            tracing::warn!("pending connect-verdict backfill failed: {error}");
        }
        self.connect_desired_running_instances(None).await;
        Ok(())
    }

    /// Fold one durable value's committed_sync stamp into the owed map.
    /// Both queue events and standalone sync-debt records share the shape.
    fn collect_owed_stamp(
        value: &Value,
        owed: &mut std::collections::HashMap<String, Vec<(crate::identity::ScopeRef, u64)>>,
    ) {
        let Some(stamp) = value.get("committed_sync") else {
            return;
        };
        let Some(service) = stamp.get("service_name").and_then(Value::as_str) else {
            return;
        };
        let Ok(scope) = serde_json::from_value::<crate::identity::ScopeRef>(
            stamp.get("scope").cloned().unwrap_or(Value::Null),
        ) else {
            return;
        };
        let Some(generation) = stamp.get("deleted_generation").and_then(Value::as_u64) else {
            return;
        };
        owed.entry(service.to_string())
            .or_default()
            .push((scope, generation));
    }

    /// Startup seed: the control panel pours mcp.json into the source of truth (registered into kv + registry).
    /// Returns false = nothing to seed (no config_path / empty file); the caller falls
    /// back to hydrating from the shared store.
    async fn seed_from_config_file(&self) -> Result<bool> {
        if !self.kernel.runtime.sync_config_file {
            // Shared store without an explicit config_path: no local file is read as seed.
            return Ok(false);
        }
        let config = self.kernel.control.config_manager.load_or_empty()?;
        if config.mcp_servers.is_empty() {
            return Ok(false);
        }
        self.kernel.execution.pool.clear().await;
        self.kernel
            .runtime
            .applied_openapi_configs
            .write()
            .await
            .clear();
        self.kernel.control.registry.clear().await;
        self.kernel.control.auth.clear_statuses().await;
        // Committed-pending unbinds whose file/instance sync is still owed:
        // a remove_scope whose definition commit landed but whose post-commit
        // writes did not. Re-registering the file's stale echo here would
        // resurrect the binding at a FRESH generation the queued event can
        // never clean (its sync is fenced to the deleted generation) — so
        // scopes whose file generation does not exceed the committed
        // deletion are stripped from the seed entirely: no allocation, no
        // instance, no definition entry, and the flushed file drops the
        // stale echo. The queued event's re-entrant sync finishes the owed
        // cleanup idempotently; a scope rebuilt AFTER the commit (file
        // generation beyond it) is a successor and seeds normally.
        let mut owed: std::collections::HashMap<String, Vec<(crate::identity::ScopeRef, u64)>> =
            std::collections::HashMap::new();
        for (_, event) in self
            .kv()
            .get_all_entities_async(crate::service::panel_feed::SERVICE_EVENTS)
            .await?
        {
            Self::collect_owed_stamp(&event, &mut owed);
        }
        // The committed-sync debt also lives in its own durable record,
        // written by the removal's definition commit itself — the only
        // moment the deleted generation is known exactly. Both surfaces
        // feed the same owed map; the records are consumed below, after
        // the flush succeeded.
        let mut debt_keys: Vec<String> = Vec::new();
        for (key, debt) in self
            .kv()
            .get_all_entities_async(crate::service::panel_feed::SERVICE_SYNC_DEBTS)
            .await?
        {
            Self::collect_owed_stamp(&debt, &mut owed);
            debt_keys.push(key);
        }
        // register_configured_definition assigns fresh never-reused
        // generations (and materializes implicit store bindings); the seed
        // must flush those assigned identities back into the file, or the
        // file keeps showing the stale generations an unbind will not match
        // — the next seed then resurrects the binding from the stale file.
        let mut seeded = config.clone();
        for (service_name, server) in &config.mcp_servers {
            let mut server = server.clone();
            if server.mcpstore.is_none()
                && owed
                    .get(service_name)
                    .into_iter()
                    .flatten()
                    .any(|(scope, _)| matches!(scope, crate::identity::ScopeRef::Store))
            {
                // A plain third-party entry carries no _mcpstore extension,
                // but its schema still declares the implicit Store binding.
                // Registering it would materialize that binding at a fresh
                // generation the queued event can never clean — exactly the
                // resurrection the explicit-extension strip above prevents.
                // The owed sync covers the whole entry: drop it from the
                // seed so the flushed file loses the stale echo too.
                seeded.mcp_servers.remove(service_name);
                continue;
            }
            if let Some(extension) = server.mcpstore.as_mut() {
                for (scope, deleted_generation) in
                    owed.get(service_name).into_iter().flatten()
                {
                    let stale = match scope {
                        crate::identity::ScopeRef::Store => extension
                            .scopes
                            .store
                            .as_ref()
                            .is_some_and(|d| d.generation <= *deleted_generation),
                        crate::identity::ScopeRef::Agent { agent_id } => extension
                            .scopes
                            .agents
                            .get(agent_id.as_str())
                            .is_some_and(|d| d.generation <= *deleted_generation),
                    };
                    if stale {
                        match scope {
                            crate::identity::ScopeRef::Store => extension.scopes.store = None,
                            crate::identity::ScopeRef::Agent { agent_id } => {
                                extension.scopes.agents.remove(agent_id.as_str());
                            }
                        }
                    }
                }
            }
            let registered = self
                .register_configured_definition(service_name, &server)
                .await?;
            seeded.mcp_servers.insert(service_name.clone(), registered);
        }
        let changed = match (
            serde_json::to_value(&seeded),
            serde_json::to_value(&config),
        ) {
            (Ok(a), Ok(b)) => a != b,
            _ => true,
        };
        if changed {
            self.kernel.control.config_manager.save(&seeded)?;
        }
        // One-shot recovery records: consumed once the flush either removed
        // their echoes or proved the world moved past them. A failed save
        // aborts the seed above, so the records survive for the next
        // restart.
        for key in debt_keys {
            self.kv()
                .delete_entity(crate::service::panel_feed::SERVICE_SYNC_DEBTS, &key)
                .await
                .ok();
        }
        Ok(true)
    }

    pub async fn load_from_source(&self) -> Result<()> {
        self.load_from_config().await?;
        // route.toml overrides depend on services already being registered.
        self.load_route_config().await?;
        Ok(())
    }

    /// Whether the seed file contains this service (only meaningful when the file is this store's seed/flush target).
    pub(crate) fn seed_file_has_service(&self, service_name: &str) -> bool {
        self.kernel.runtime.sync_config_file
            && self
                .kernel
                .control
                .config_manager
                .load_or_empty()
                .map(|config| config.mcp_servers.contains_key(service_name))
                .unwrap_or(false)
    }

    pub async fn get_definition_config(&self, service_name: &str) -> Result<Option<Value>> {
        Ok(self
            .definition_server_config(service_name)
            .await?
            .map(|server| {
                serde_json::to_value(server)
                    .map_err(|error| Error::new(FailureCode::Internal, error.to_string()))
            })
            .transpose()?)
    }

    /// For shared-store write paths. Reads this one definition only; never flushes the whole table into the caller's registry.
    pub(crate) async fn definition_server_config(
        &self,
        service_name: &str,
    ) -> Result<Option<ServerConfig>> {
        let Some(definition) = self.definition_from_kv(service_name).await? else {
            return Ok(None);
        };
        Ok(Some(Self::server_config_from_definition(&definition)?))
    }

    pub async fn get_effective_config(
        &self,
        service_name: &str,
        scope: &ScopeRef,
    ) -> Result<Option<Value>> {
        let instance_id =
            ServiceInstanceKey::new(service_name.to_string(), scope.clone()).instance_id();
        Ok(self
            .instance_from_kv(instance_id)
            .await?
            .map(|instance| Value::Object(instance.effective_config)))
    }

    pub(crate) async fn resolved_instance_lifecycle(
        &self,
        instance_id: InstanceId,
    ) -> Result<crate::config::ResolvedServiceLifecycle> {
        let instance = self
            .kernel
            .control
            .registry
            .find_instance(instance_id)
            .await
            .ok_or_else(|| Error::new(FailureCode::ServiceNotFound, instance_id.to_string()))?;
        let definition = self
            .kernel
            .control
            .registry
            .find_definition(&instance.service_name)
            .await
            .ok_or_else(|| {
                Error::new(FailureCode::ServiceNotFound, instance.service_name.clone())
            })?;
        let config = Self::server_config_from_definition(&definition)?;
        Ok(config.resolved_lifecycle_for_scope(
            &instance.scope,
            &self
                .kernel
                .runtime
                .runtime_config
                .service_lifecycle_defaults,
        ))
    }

    pub(crate) async fn ensure_service_auto_start_allowed(
        &self,
        instance_id: InstanceId,
    ) -> Result<()> {
        let state = self
            .kernel
            .control
            .state
            .get(instance_id)
            .await?
            .ok_or_else(|| Error::new(FailureCode::ServiceNotFound, instance_id.to_string()))?;
        if state.phase == crate::state::RuntimePhase::Running {
            return Ok(());
        }
        let lifecycle = self.resolved_instance_lifecycle(instance_id).await?;
        if lifecycle.startup_policy == StartupPolicy::Manual {
            return Err(Error::new(FailureCode::Internal, format!(
                "Service instance {instance_id} uses startup_policy=manual; start it explicitly before use"
            )));
        }
        Ok(())
    }

    /// Registers the definition and its instances, assigning every declared
    /// scope a server-side binding identity. Returns the identity-assigned
    /// config: callers that persist the config elsewhere (the mcp.json file
    /// sync) must use it, so every persisted surface carries the same
    /// generation the KV definition committed.
    pub(crate) async fn register_configured_definition(
        &self,
        service_name: &str,
        config: &ServerConfig,
    ) -> Result<ServerConfig> {
        let now = chrono::Utc::now().timestamp();
        let scopes = config.scopes();
        let existing_instances = self
            .kernel
            .control
            .registry
            .list_instances()
            .await
            .into_iter()
            .filter(|instance| instance.service_name == service_name)
            .map(|instance| (instance.instance_id, instance))
            .collect::<std::collections::HashMap<_, _>>();
        // Server-assigned binding identity: every (re)write of a binding
        // through this funnel (add, import, seed, reset-rebuild) takes a
        // fresh never-reused generation from the shared counter — the same
        // write-epoch semantics as the declare path — so a definition is
        // never committed with the schema-default generation 0 that a stale
        // queued unbind (premise 0) could match. Descriptors arriving with
        // the event carry whatever generation the caller echoed back
        // (usually 0: the field is omitted on the wire); it is never
        // trusted here.
        let mut config = config.clone();
        // A plain third-party entry has no _mcpstore extension and its
        // implicit store binding would otherwise stay at the schema-default
        // generation 0 with no counter entry — no durable identity at all.
        // Materialize first so the generation loop below assigns every
        // declared binding a real never-reused generation.
        config.ensure_native_scopes();
        if let Some(extension) = config.mcpstore.as_mut() {
            for scope in scopes.scopes() {
                let Some(descriptor) = extension.scopes.descriptor_mut(&scope) else {
                    continue;
                };
                descriptor.generation = self
                    .kernel
                    .control
                    .next_binding_generation(self, service_name, &scope)
                    .await?;
            }
        }
        self.sync_definition_projection(service_name, &config, now)
            .await?;

        let mut declared_instance_ids = std::collections::HashSet::new();
        for scope in scopes.scopes() {
            let scope_revision = config.scope_revision(&scope).unwrap_or(1);
            let effective_config = config
                .effective_config(&scope)
                .map_err(|message| Error::new(FailureCode::ConfigInvalid, message))?;
            let effective_server_config =
                serde_json::from_value::<ServerConfig>(Value::Object(effective_config.clone()))
                    .map_err(|error| Error::new(FailureCode::Internal, error.to_string()))?;
            let effective_auth = effective_server_config.auth;
            let effective_method = effective_server_config.auth_method;
            let transport = effective_config
                .get("transport")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| {
                    if effective_config.contains_key("url") {
                        "streamable-http".to_string()
                    } else if effective_config.contains_key("command") {
                        "stdio".to_string()
                    } else {
                        "unknown".to_string()
                    }
                });
            let url = effective_config
                .get("url")
                .and_then(Value::as_str)
                .map(str::to_string);
            let command = effective_config
                .get("command")
                .and_then(Value::as_str)
                .map(str::to_string);
            let instance_id =
                ServiceInstanceKey::new(service_name.to_string(), scope.clone()).instance_id();
            declared_instance_ids.insert(instance_id);
            let mut instance = ServiceInstance {
                instance_id,
                service_name: service_name.to_string(),
                scope: scope.clone(),
                transport,
                url,
                command,
                tools: Vec::new(),
                effective_config,
                config_revision: ConfigRevision {
                    base_revision: config.definition_revision(),
                    scope_revision,
                },
                applied_config_revision: None,
                added_time: now,
            };
            if let Some(existing) = existing_instances.get(&instance_id) {
                instance.tools = existing.tools.clone();
                instance.applied_config_revision = existing.applied_config_revision;
                instance.added_time = existing.added_time;
            }
            self.kernel
                .control
                .registry
                .register_instance(instance)
                .await;
            self.upsert_instance_projection(instance_id).await?;
            self.kernel
                .control
                .auth
                .initialize_status(instance_id, &effective_auth, effective_method)
                .await;
        }

        for instance_id in existing_instances.keys().copied() {
            if declared_instance_ids.contains(&instance_id) {
                continue;
            }
            self.kernel.execution.pool.remove(instance_id).await.ok();
            self.kernel
                .runtime
                .applied_openapi_configs
                .write()
                .await
                .remove(&instance_id);
            self.kernel
                .control
                .registry
                .unregister_instance(instance_id)
                .await;
            self.kernel.control.auth.remove_status(instance_id).await;
            self.remove_instance_projection(instance_id).await?;
        }
        Ok(config)
    }

    pub(crate) async fn sync_definition_projection(
        &self,
        service_name: &str,
        config: &ServerConfig,
        now: i64,
    ) -> Result<()> {
        let extension = config.mcpstore.as_ref();
        let added_time = self
            .kernel
            .control
            .registry
            .find_definition(service_name)
            .await
            .map(|definition| definition.added_time)
            .unwrap_or(now);
        let definition = ServiceDefinition {
            service_name: service_name.to_string(),
            base_config: config.base_config(),
            scopes: config.scopes(),
            lifecycle: extension.and_then(|value| value.lifecycle.clone()),
            handshake_mode: extension.and_then(|value| value.handshake_mode),
            protocol_version: extension.and_then(|value| value.protocol_version.clone()),
            base_revision: config.definition_revision(),
            metadata: extension
                .map(|value| value.extra.clone())
                .unwrap_or_default(),
            added_time,
        };
        self.kernel
            .control
            .registry
            .register_definition(definition.clone())
            .await;
        self.upsert_definition_projection(&definition).await
    }

    /// Same projection as [`Self::sync_definition_projection`], but the KV
    /// entity lands through a revision CAS against `expected_revision` and
    /// the in-memory registry is only refreshed when the write landed.
    /// `Ok(false)` means another writer rewrote the definition entity in
    /// between: their state is newer, and this caller must not clobber it —
    /// the caller treats it as having lost ownership of the definition.
    pub(crate) async fn sync_definition_projection_if_unchanged(
        &self,
        service_name: &str,
        config: &ServerConfig,
        now: i64,
        expected_revision: &openkeyv::Revision,
    ) -> Result<bool> {
        let extension = config.mcpstore.as_ref();
        let added_time = self
            .kernel
            .control
            .registry
            .find_definition(service_name)
            .await
            .map(|definition| definition.added_time)
            .unwrap_or(now);
        let definition = ServiceDefinition {
            service_name: service_name.to_string(),
            base_config: config.base_config(),
            scopes: config.scopes(),
            lifecycle: extension.and_then(|value| value.lifecycle.clone()),
            handshake_mode: extension.and_then(|value| value.handshake_mode),
            protocol_version: extension.and_then(|value| value.protocol_version.clone()),
            base_revision: config.definition_revision(),
            metadata: extension
                .map(|value| value.extra.clone())
                .unwrap_or_default(),
            added_time,
        };
        let entity = ServiceDefinitionEntity::from(&definition);
        match self
            .kernel
            .persistence
            .kv
            .compare_and_put_entity_revision(
                "service_definitions",
                service_name,
                expected_revision,
                serde_json::to_value(entity).unwrap_or_default(),
            )
            .await
        {
            Ok(Some(_)) => {
                self.kernel
                    .control
                    .registry
                    .register_definition(definition)
                    .await;
                Ok(true)
            }
            Ok(None) => Ok(false),
            Err(crate::kv::KvError::Conflict(_)) => Ok(false),
            Err(error) => Err(Error::from(error)),
        }
    }

    pub(crate) fn server_config_from_definition(
        definition: &ServiceDefinition,
    ) -> Result<ServerConfig> {
        let mut config: ServerConfig = serde_json::from_value(Value::Object(
            definition.base_config.clone(),
        ))
        .map_err(|error| {
            Error::new(
                FailureCode::Internal,
                format!(
                    "Service definition '{}' cannot be decoded: {error}",
                    definition.service_name
                ),
            )
        })?;
        config.mcpstore = Some(McpStoreExtension {
            scopes: definition.scopes.clone(),
            lifecycle: definition.lifecycle.clone(),
            handshake_mode: definition.handshake_mode,
            protocol_version: definition.protocol_version.clone(),
            revision: definition.base_revision,
            extra: definition.metadata.clone(),
        });
        Ok(config)
    }
}
