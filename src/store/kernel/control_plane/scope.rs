use serde_json::Value;

use crate::config::ScopeDescriptor;
use crate::store::prelude::*;
use crate::store::{ControlPlane, MCPStore};

impl ControlPlane {
    pub async fn declare_service_scope(
        &self,
        store: &MCPStore,
        service_name: &str,
        scope: &ScopeRef,
        descriptor: ScopeDescriptor,
    ) -> Result<InstanceId> {
        let instance_id =
            ServiceInstanceKey::new(service_name.to_string(), scope.clone()).instance_id();
        if store.definition_from_kv(service_name).await?.is_none()
            && !store.seed_file_has_service(service_name)
        {
            return Err(Error::new(
                FailureCode::ServiceNotFound,
                service_name.to_string(),
            ));
        }
        store
            .put_service_event(serde_json::json!({
                "op": "declare_scope",
                "service_name": service_name,
                "scope": scope,
                "descriptor": descriptor,
            }))
            .await?;
        Ok(instance_id)
    }

    pub(crate) async fn apply_declare_service_scope(
        &self,
        store: &MCPStore,
        service_name: &str,
        scope: &ScopeRef,
        mut descriptor: ScopeDescriptor,
    ) -> Result<InstanceId> {
        let instance_id =
            ServiceInstanceKey::new(service_name.to_string(), scope.clone()).instance_id();

        let mut config = store.show_config_entry().await?;
        let server = config
            .mcp_servers
            .get_mut(service_name)
            .ok_or_else(|| Error::new(FailureCode::ServiceNotFound, service_name.to_string()))?;
        server.ensure_native_scopes();
        let extension = server
            .mcpstore
            .as_mut()
            .expect("ensure_native_scopes must materialize _mcpstore");
        // handshake_mode is a definition-level override, not per-scope: pull it
        // out of the descriptor before storing so it does not leak into scope
        // state, then apply it to the definition extension below.
        let handshake_override = descriptor.handshake_mode.take();
        // This revision tracks the config applied by the live connection. Lifecycle
        // policy is read from the definition at decision time, not at handshake.
        descriptor.revision = match extension.scopes.descriptor(scope) {
            Some(existing) if existing.config == descriptor.config => existing.revision.max(1),
            Some(existing) => existing.revision.max(1).saturating_add(1),
            None => 1,
        };
        let policy_only = extension.scopes.descriptor(scope).is_some_and(|existing| {
            existing.config == descriptor.config && existing.lifecycle != descriptor.lifecycle
        }) && handshake_override.is_none_or(|mode| Some(mode) == extension.handshake_mode);
        if let Some(mode) = handshake_override {
            extension.handshake_mode = Some(mode);
        }
        match scope {
            ScopeRef::Store => extension.scopes.store = Some(descriptor),
            ScopeRef::Agent { agent_id } => {
                extension.scopes.agents.insert(agent_id.clone(), descriptor);
            }
        }

        let server = server.clone();
        if store.kernel.runtime.sync_config_file {
            store.kernel.control.config_manager.save(&config)?;
        }

        if policy_only {
            // No instance projection changed. In particular, don't replace a live
            // registry entry with a snapshot racing a concurrent tool refresh.
            store
                .sync_definition_projection(service_name, &server, chrono::Utc::now().timestamp())
                .await?;
            return Ok(instance_id);
        }
        let effective_config = server
            .effective_config(scope)
            .map_err(|message| Error::new(FailureCode::ConfigInvalid, message))?;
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
        let previous = store
            .kernel
            .control
            .registry
            .find_instance(instance_id)
            .await;
        let now = chrono::Utc::now().timestamp();
        let instance = ServiceInstance {
            instance_id,
            service_name: service_name.to_string(),
            scope: scope.clone(),
            transport,
            url,
            command,
            tools: previous
                .as_ref()
                .map(|instance| instance.tools.clone())
                .unwrap_or_default(),
            effective_config,
            config_revision: ConfigRevision {
                base_revision: server.definition_revision(),
                scope_revision: server.scope_revision(scope).unwrap_or(1),
            },
            applied_config_revision: previous
                .as_ref()
                .and_then(|instance| instance.applied_config_revision),
            added_time: previous
                .as_ref()
                .map(|instance| instance.added_time)
                .unwrap_or(now),
        };
        store
            .kernel
            .control
            .registry
            .register_instance(instance)
            .await;
        store
            .sync_definition_projection(service_name, &server, now)
            .await?;
        store.upsert_instance_projection(instance_id).await?;
        Ok(instance_id)
    }

    /// Read-only view of one scope descriptor (`None` when the scope is not
    /// declared). Lets clients echo back settings they must not lose on a
    /// full-descriptor write, e.g. the edit form passing `lifecycle` through.
    pub async fn get_service_scope_descriptor(
        &self,
        store: &MCPStore,
        service_name: &str,
        scope: &ScopeRef,
    ) -> Result<Option<ScopeDescriptor>> {
        let config = store.show_config_entry().await?;
        let Some(server) = config.mcp_servers.get(service_name) else {
            return Err(Error::new(
                FailureCode::ServiceNotFound,
                service_name.to_string(),
            ));
        };
        Ok(server
            .mcpstore
            .as_ref()
            .and_then(|extension| extension.scopes.descriptor(scope))
            .cloned())
    }

    /// Writes the scope's `auth` member and `auth_method` intent without
    /// touching anything else on that scope (other config keys, lifecycle) or
    /// the definition. This is the first-login write path: a user click opts a
    /// single scope into OAuth, and every pre-existing scope setting survives.
    /// `None` auth removes the grant (switching to a header-based or
    /// no-authentication method must not leave a stale OAuth grant behind).
    /// Payloads are validated here so an invalid config fails at the trust
    /// boundary instead of poisoning the descriptor.
    pub async fn patch_service_scope_auth(
        &self,
        store: &MCPStore,
        service_name: &str,
        scope: &ScopeRef,
        auth: Option<serde_json::Value>,
        auth_method: Option<crate::auth::AuthMethod>,
    ) -> Result<InstanceId> {
        if let Some(auth) = &auth {
            if serde_json::from_value::<crate::config::AuthConfig>(auth.clone()).is_err() {
                return Err(Error::new(
                    FailureCode::ConfigInvalid,
                    format!("auth config for service '{service_name}' is not a valid AuthConfig"),
                ));
            }
        }
        let config = store.show_config_entry().await?;
        let server = config
            .mcp_servers
            .get(service_name)
            .ok_or_else(|| Error::new(FailureCode::ServiceNotFound, service_name.to_string()))?;
        let mut descriptor = server
            .mcpstore
            .as_ref()
            .and_then(|extension| extension.scopes.descriptor(scope))
            .cloned()
            .unwrap_or_default();
        match auth {
            Some(auth) => {
                descriptor.config.insert("auth".to_string(), auth);
            }
            None => {
                descriptor.config.remove("auth");
            }
        }
        if let Some(method) = auth_method {
            descriptor
                .config
                .insert("auth_method".to_string(), serde_json::json!(method));
        }
        drop(config);
        self.apply_declare_service_scope(store, service_name, scope, descriptor)
            .await
    }

    pub async fn remove_service_scope(
        &self,
        store: &MCPStore,
        service_name: &str,
        scope: &ScopeRef,
    ) -> Result<()> {
        store
            .put_service_event(serde_json::json!({
                "op": "remove_scope",
                "service_name": service_name,
                "scope": scope,
            }))
            .await
    }

    pub(crate) async fn apply_remove_service_scope(
        &self,
        store: &MCPStore,
        service_name: &str,
        scope: &ScopeRef,
    ) -> Result<()> {
        #[cfg(test)]
        if store.namespace().starts_with("rr4-") {
            // Test fault-probe: count business unbind invocations so the
            // reliability regressions can assert "no third unbind".
            use std::sync::atomic::Ordering::SeqCst;
            let calls = crate::kv::entity::event_faults::CALLS.fetch_add(1, SeqCst) + 1;
            let pane = if store.kv() as *const _ as usize
                == crate::kv::entity::event_faults::B.load(SeqCst)
            {
                "B"
            } else {
                "A"
            };
            eprintln!("[rr4] apply_remove_service_scope #{calls} pane={pane} svc={service_name} scope={scope:?}");
        }
        let mut config = store.show_config_entry().await?;
        let server = config
            .mcp_servers
            .get_mut(service_name)
            .ok_or_else(|| Error::new(FailureCode::ServiceNotFound, service_name.to_string()))?;
        server.ensure_native_scopes();
        let extension = server
            .mcpstore
            .as_mut()
            .expect("ensure_native_scopes must materialize _mcpstore");
        let removed = match scope {
            ScopeRef::Store => extension.scopes.store.take(),
            ScopeRef::Agent { agent_id } => extension.scopes.agents.remove(agent_id),
        };
        if removed.is_none() {
            // Deterministic rejection: the binding is already gone. A business
            // code (not Internal) lets the event consumer close the event with
            // this exact reason instead of retrying it forever.
            return Err(Error::new(
                FailureCode::ConfigConflict,
                format!("Scope {scope:?} is not declared for service '{service_name}'"),
            ));
        }

        let server = server.clone();
        if store.kernel.runtime.sync_config_file {
            store.kernel.control.config_manager.save(&config)?;
        }

        let instance_id =
            ServiceInstanceKey::new(service_name.to_string(), scope.clone()).instance_id();
        store.kernel.execution.pool.remove(instance_id).await.ok();
        store
            .kernel
            .runtime
            .applied_openapi_configs
            .write()
            .await
            .remove(&instance_id);
        store
            .kernel
            .control
            .registry
            .unregister_instance(instance_id)
            .await;
        store.kernel.control.auth.remove_status(instance_id).await;
        store
            .sync_definition_projection(service_name, &server, chrono::Utc::now().timestamp())
            .await?;
        store.remove_instance_projection(instance_id).await?;
        Ok(())
    }
}
