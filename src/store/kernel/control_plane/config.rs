use crate::store::prelude::*;
use crate::store::{ControlPlane, MCPStore};

impl ControlPlane {
    pub async fn reset_config(&self, store: &MCPStore) -> Result<()> {
        store
            .put_service_event(serde_json::json!({ "op": "reset_config" }))
            .await
    }

    pub(crate) async fn apply_reset_config(&self, store: &MCPStore) -> Result<()> {
        if store.kernel.runtime.sync_config_file {
            store
                .kernel
                .control
                .config_manager
                .save(&crate::config::McpConfig::default())?;
        }
        store.kernel.execution.pool.clear().await;
        store
            .kernel
            .runtime
            .applied_openapi_configs
            .write()
            .await
            .clear();
        store.kernel.control.registry.clear().await;
        store.kernel.control.auth.clear_statuses().await;
        let snapshot = store.kernel.persistence.kv.snapshot().await?;
        for (entity_type, entries) in snapshot.entities {
            // Execution metadata is owned by the consumer loop, not user
            // state: reset must not delete queued events mid-flight (a
            // deleted claim turns any later failure into a lost retry — the
            // consumer decides their outcome through its own recovery), and
            // binding generations must never restart (a reused generation
            // would let a stale unbind match the rebuilt binding it was
            // written to refuse).
            if entity_type == crate::service::panel_feed::SERVICE_EVENTS
                || entity_type == crate::kv::collections::BINDING_GENERATIONS
            {
                continue;
            }
            for key in entries.keys() {
                store
                    .kernel
                    .persistence
                    .kv
                    .delete_entity(&entity_type, key)
                    .await?;
            }
        }
        for (relation_type, entries) in snapshot.relations {
            for key in entries.keys() {
                store
                    .kernel
                    .persistence
                    .kv
                    .delete_relation(&relation_type, key)
                    .await?;
            }
        }
        for (state_type, entries) in snapshot.states {
            if state_type == crate::kv::layer::KV_SCHEMA_STATE {
                continue;
            }
            for key in entries.keys() {
                store
                    .kernel
                    .persistence
                    .kv
                    .delete_state(&state_type, key)
                    .await?;
            }
        }
        for (event_type, entries) in snapshot.events {
            for key in entries.keys() {
                store
                    .kernel
                    .persistence
                    .kv
                    .delete_event(&event_type, key)
                    .await?;
            }
        }
        Ok(())
    }

    pub async fn reset_scope(&self, store: &MCPStore, scope: &ScopeRef) -> Result<()> {
        store
            .put_service_event(serde_json::json!({
                "op": "reset_scope",
                "scope": scope,
            }))
            .await
    }

    pub(crate) async fn apply_reset_scope(&self, store: &MCPStore, scope: &ScopeRef) -> Result<()> {
        let mut config = store.show_config_entry().await?;
        let mut removed = Vec::new();
        let mut changed_definitions = Vec::new();
        for (service_name, server) in &mut config.mcp_servers {
            let Some(extension) = server.mcpstore.as_mut() else {
                if matches!(scope, ScopeRef::Store) {
                    server.ensure_native_scopes();
                    if let Some(extension) = server.mcpstore.as_mut() {
                        extension.scopes.store = None;
                    }
                    removed.push(ServiceInstanceKey::new(
                        service_name.clone(),
                        ScopeRef::Store,
                    ));
                    changed_definitions.push((service_name.clone(), server.clone()));
                }
                continue;
            };
            let existed = match scope {
                ScopeRef::Store => extension.scopes.store.take().is_some(),
                ScopeRef::Agent { agent_id } => extension.scopes.agents.remove(agent_id).is_some(),
            };
            if existed {
                removed.push(ServiceInstanceKey::new(service_name.clone(), scope.clone()));
                changed_definitions.push((service_name.clone(), server.clone()));
            }
        }
        if store.kernel.runtime.sync_config_file {
            store.kernel.control.config_manager.save(&config)?;
        }

        let instance_ids = removed
            .into_iter()
            .map(|key| key.instance_id())
            .collect::<Vec<_>>();
        for instance_id in &instance_ids {
            store.kernel.execution.pool.remove(*instance_id).await.ok();
            store
                .kernel
                .runtime
                .applied_openapi_configs
                .write()
                .await
                .remove(instance_id);
            store
                .kernel
                .control
                .registry
                .unregister_instance(*instance_id)
                .await;
            store.kernel.control.auth.remove_status(*instance_id).await;
        }

        let now = chrono::Utc::now().timestamp();
        for (service_name, server) in changed_definitions {
            store
                .sync_definition_projection(&service_name, &server, now)
                .await?;
        }
        for instance_id in instance_ids {
            store.remove_instance_projection(instance_id).await?;
        }
        Ok(())
    }
}
