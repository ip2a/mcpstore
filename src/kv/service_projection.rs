use std::hash::{Hash, Hasher};

use crate::identity::{InstanceId, ScopeRef};
use crate::kv::models::{
    ContextToolVisibilityState, InstanceToolRelation, ServiceDefinitionEntity,
    ServiceInstanceEntity, SessionServiceRelation, SessionToolVisibility, ToolEntity,
    ToolPreferenceState,
};
use crate::kv::KvError;
use crate::registry::{ServiceDefinition, ServiceInstance, ToolInfo};
use crate::routing::ToolRouteRule;
use crate::state::{AuthState, DesiredState, ServiceState};
use crate::store::prelude::*;

/// The pre-write KV state of an instance's tools surface: whether the
/// relation existed (and its exact bytes) and the old bytes of every
/// entity key the write is about to touch. Captured before any write so a
/// failed write can be rolled back byte-exactly — a `None` relation
/// restores to nonexistence, keeping "never synced" distinct from
/// "synced with zero tools".
#[derive(Debug, Clone, Default)]
pub(crate) struct ToolsProjectionSnapshot {
    relation: Option<serde_json::Value>,
    entities: Vec<(String, Option<serde_json::Value>)>,
}

/// What one tools-surface write landed: each entity put that succeeded
/// (key + exact value, in write order) and the relation bytes if its put
/// succeeded. Filled DURING the write through interior mutability, so the
/// paired snapshot knows the partial prefix even when the write future is
/// dropped mid-way by a cancelled span.
#[derive(Debug, Default)]
pub(crate) struct ToolsProjectionWritten {
    entities: std::sync::Mutex<Vec<(String, serde_json::Value)>>,
    relation: std::sync::Mutex<Option<serde_json::Value>>,
}

impl ToolsProjectionWritten {
    fn record_entity(&self, key: String, value: serde_json::Value) {
        self.entities
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push((key, value));
    }

    fn record_relation(&self, value: serde_json::Value) {
        *self
            .relation
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(value);
    }

    fn entities(&self) -> Vec<(String, serde_json::Value)> {
        self.entities
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn relation(&self) -> Option<serde_json::Value> {
        self.relation
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

/// Snapshot + written record of one tools-surface write: everything a
/// rollback needs. Shared with the commit's restore point, so both the
/// inline error branch and the hard-timeout boundary unwind from the same
/// facts.
#[derive(Debug, Default)]
pub(crate) struct ToolsProjectionUndo {
    snapshot: ToolsProjectionSnapshot,
    written: ToolsProjectionWritten,
}

impl ToolsProjectionUndo {
    /// Build the undo for a write about to touch `tools`: snapshot first,
    /// write second.
    pub(crate) async fn capture(
        store: &MCPStore,
        instance_id: InstanceId,
        tools: &[ToolInfo],
    ) -> Result<std::sync::Arc<Self>> {
        Ok(std::sync::Arc::new(Self {
            snapshot: store
                .snapshot_instance_tools_projection(instance_id, tools)
                .await?,
            written: ToolsProjectionWritten::default(),
        }))
    }
}

impl MCPStore {
    pub(crate) async fn upsert_instance_projection(&self, instance_id: InstanceId) -> Result<()> {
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

        // The instance entity is the authority surface a rollback is
        // judged by: write it first, so a slow derived projection write
        // (which a fault can hold indefinitely) never keeps the authority
        // half-restored behind it.
        self.kernel
            .persistence
            .kv
            .put_entity(
                "service_instances",
                &instance_id.to_string(),
                serde_json::to_value(Self::instance_entity(&instance)).unwrap_or_default(),
            )
            .await?;
        self.upsert_definition_projection(&definition).await?;

        if let ScopeRef::Agent { agent_id } = &instance.scope {
            self.upsert_agent_instance_relation(agent_id, &instance, instance.added_time)
                .await?;
        }

        if self.kernel.control.state.get(instance_id).await?.is_none() {
            let config: crate::config::ServerConfig = serde_json::from_value(
                serde_json::Value::Object(instance.effective_config.clone()),
            )
            .map_err(|error| {
                Error::new(
                    FailureCode::Internal,
                    format!("Effective config for instance {instance_id} is invalid: {error}"),
                )
            })?;
            let auth = match config.auth {
                crate::auth::AuthConfig::None => AuthState::NotRequired,
                crate::auth::AuthConfig::OAuthAuthorizationCode(_)
                | crate::auth::AuthConfig::OAuthClientCredentials(_)
                | crate::auth::AuthConfig::OAuthJwtBearer(_) => AuthState::Unauthenticated,
            };
            // effective_config is the base config for connections, without _mcpstore extensions;
            // lifecycle must be resolved from the definition (same source as resolved_instance_lifecycle).
            let lifecycle = Self::server_config_from_definition(&definition)?
                .resolved_lifecycle_for_scope(
                    &instance.scope,
                    &self
                        .kernel
                        .runtime
                        .runtime_config
                        .service_lifecycle_defaults,
                );
            // keep_alive=true implies a resident expectation: desired=Running handed to the existing self-healing loop
            // (disconnect reconnects); an explicit disconnect to Stopped still wins and is never overridden.
            let desired = if lifecycle.startup_policy == crate::config::StartupPolicy::OnStoreStart
                || lifecycle.keep_alive
            {
                DesiredState::Running
            } else {
                DesiredState::Stopped
            };
            self.kernel
                .control
                .state
                .create(ServiceState::new(
                    instance_id,
                    instance.service_name.clone(),
                    instance.scope.clone(),
                    desired,
                    auth,
                    instance.added_time,
                ))
                .await?;
        }
        self.kernel
            .persistence
            .kv
            .put_event(
                "instance",
                &format!("{instance_id}:added:{}", instance.added_time),
                serde_json::json!({
                    "event": "instance_added",
                    "instance_id": instance_id,
                    "service_name": instance.service_name,
                    "scope": instance.scope,
                    "timestamp": instance.added_time
                }),
            )
            .await?;
        Ok(())
    }

    pub(crate) async fn upsert_instance_tools_projection(
        &self,
        instance_id: InstanceId,
        tools: &[ToolInfo],
    ) -> Result<()> {
        self.write_instance_tool_surface(
            instance_id,
            tools,
            true,
            &ToolsProjectionUndo::default(),
        )
        .await
    }

    /// Capture the pre-write KV state of the instance's tools surface: the
    /// relation as it was (None = the instance was never synced) and the
    /// old bytes of every entity key the write is about to touch. Pair the
    /// result with the write through [`ToolsProjectionUndo`] and the failed
    /// write can be rolled back byte-exactly.
    pub(crate) async fn snapshot_instance_tools_projection(
        &self,
        instance_id: InstanceId,
        tools: &[ToolInfo],
    ) -> Result<ToolsProjectionSnapshot> {
        let kv = &self.kernel.persistence.kv;
        let keys: Vec<String> = tools
            .iter()
            .map(|tool| Self::instance_tool_key(instance_id, &tool.name))
            .collect();
        let entities: Vec<(String, Option<serde_json::Value>)> = keys
            .clone()
            .into_iter()
            .zip(kv.get_entities_many("tools", &keys).await?.into_iter())
            .collect();
        let relation = kv
            .get_relation("instance_tools", &instance_id.to_string())
            .await?;
        Ok(ToolsProjectionSnapshot { relation, entities })
    }

    /// Roll the tools surface back to the exact bytes `undo.snapshot`
    /// captured before the failed write. Only what `undo.written` shows
    /// this write actually put is undone, and only while the current bytes
    /// still equal what this write left: a successor that already rewrote
    /// a key keeps its value. A relation that did not exist before goes
    /// back to not existing — discovery keeps treating the instance as
    /// never synced, so an on-demand connect can start over. Emits no
    /// connect event — a restore is not a connect.
    pub(crate) async fn restore_instance_tools_projection(
        &self,
        instance_id: InstanceId,
        undo: &ToolsProjectionUndo,
        attempt: u64,
    ) -> Result<()> {
        let kv = &self.kernel.persistence.kv;
        for (key, new_value) in undo.written.entities() {
            // Ownership arbitration at the commit stamp: a successor that
            // actually COMMITTED owns the surface — stop undoing instead of
            // overwriting what it wrote. A successor that merely claimed
            // does not orphan the undo: if it fails, the surface must
            // return to the last real commit. A successor's intermediate
            // (uncommitted) rewrites need no guard here — the byte
            // equality below only undoes keys still holding this write's
            // own bytes.
            if self.kernel.execution.pool.connection_committed(instance_id) {
                tracing::info!(
                    %instance_id,
                    attempt,
                    "[CONNECT] tools restore abandoned mid-pass: a newer attempt committed the instance"
                );
                return Ok(());
            }
            let Some((_, old_value)) = undo
                .snapshot
                .entities
                .iter()
                .find(|(snapshot_key, _)| snapshot_key == &key)
            else {
                continue;
            };
            if kv.get_entity("tools", &key).await?.as_ref() != Some(&new_value) {
                continue;
            }
            match old_value {
                Some(old) => kv.put_entity("tools", &key, old.clone()).await?,
                None => kv.delete_entity("tools", &key).await?,
            }
        }
        if let Some(new_relation) = undo.written.relation() {
            if kv
                .get_relation("instance_tools", &instance_id.to_string())
                .await?
                .as_ref()
                == Some(&new_relation)
            {
                match &undo.snapshot.relation {
                    Some(old) => {
                        kv.put_relation(
                            "instance_tools",
                            &instance_id.to_string(),
                            old.clone(),
                        )
                        .await?
                    }
                    None => {
                        kv.delete_relation("instance_tools", &instance_id.to_string())
                            .await?
                    }
                }
            }
        }
        Ok(())
    }

    /// The one writer of the tools entity + relation surface; `emit_event`
    /// appends the instance_connected event (restore rewrites must not).
    /// Every successful put is recorded into `undo.written` — the paired
    /// snapshot then knows exactly which bytes a rollback may undo.
    pub(crate) async fn write_instance_tool_surface(
        &self,
        instance_id: InstanceId,
        tools: &[ToolInfo],
        emit_event: bool,
        undo: &ToolsProjectionUndo,
    ) -> Result<()> {
        let instance = self
            .kernel
            .control
            .registry
            .find_instance(instance_id)
            .await
            .ok_or_else(|| Error::new(FailureCode::ServiceNotFound, instance_id.to_string()))?;
        let now = chrono::Utc::now().timestamp();
        let mut relation_tools = Vec::with_capacity(tools.len());
        for tool in tools {
            let entity = ToolEntity {
                instance_id,
                service_name: instance.service_name.clone(),
                scope: instance.scope.clone(),
                tool_name: tool.name.clone(),
                title: tool.title.clone(),
                description: tool.description.clone(),
                input_schema: tool.input_schema.clone(),
                output_schema: tool.output_schema.clone(),
                annotations: tool.annotations.clone(),
                icons: tool.icons.clone(),
                meta: tool.meta.clone(),
                created_time: now,
                tool_hash: Self::tool_content_hash(instance_id, tool),
            };
            let key = Self::instance_tool_key(instance_id, &tool.name);
            let value = serde_json::to_value(entity).unwrap_or_default();
            self.kernel
                .persistence
                .kv
                .put_entity("tools", &key, value.clone())
                .await?;
            undo.written.record_entity(key, value);
            relation_tools.push(tool.name.clone());
        }

        let relation = InstanceToolRelation {
            instance_id,
            service_name: instance.service_name.clone(),
            scope: instance.scope.clone(),
            tools: relation_tools,
        };
        let relation_value = serde_json::to_value(relation).unwrap_or_default();
        self.kernel
            .persistence
            .kv
            .put_relation(
                "instance_tools",
                &instance_id.to_string(),
                relation_value.clone(),
            )
            .await?;
        undo.written.record_relation(relation_value);
        if emit_event {
            self.kernel
                .persistence
                .kv
                .put_event(
                    "instance",
                    &format!("{instance_id}:connected:{now}"),
                    serde_json::json!({
                        "event": "instance_connected",
                        "instance_id": instance_id,
                        "service_name": instance.service_name,
                        "scope": instance.scope,
                        "timestamp": now,
                        "tools_count": tools.len()
                    }),
                )
                .await?;
        }
        Ok(())
    }

    pub(crate) async fn remove_instance_projection(&self, instance_id: InstanceId) -> Result<()> {
        if let Some(supervisor) = self.kernel.execution.supervisor.get() {
            supervisor.remove(instance_id).await;
        }
        if let Some(value) = self
            .kernel
            .persistence
            .kv
            .get_relation("instance_tools", &instance_id.to_string())
            .await?
        {
            let relation: InstanceToolRelation =
                serde_json::from_value(value).map_err(|error| {
                    Error::new(
                        FailureCode::Internal,
                        format!("Instance tool relation deserialization failed: {error}"),
                    )
                })?;
            for tool_name in relation.tools {
                self.kernel
                    .persistence
                    .kv
                    .delete_entity("tools", &Self::instance_tool_key(instance_id, &tool_name))
                    .await?;
            }
        }

        self.kernel
            .persistence
            .kv
            .delete_entity("service_instances", &instance_id.to_string())
            .await?;
        self.kernel
            .persistence
            .kv
            .delete_relation("instance_tools", &instance_id.to_string())
            .await?;
        self.kernel.control.state.delete(instance_id).await?;
        self.remove_instance_from_session_relations(instance_id)
            .await?;
        self.remove_instance_owned_states(instance_id).await?;
        self.remove_instance_from_agent_relations(instance_id)
            .await?;

        let now = chrono::Utc::now().timestamp();
        self.kernel
            .persistence
            .kv
            .put_event(
                "instance",
                &format!("{instance_id}:removed:{now}"),
                serde_json::json!({
                    "event": "instance_removed",
                    "instance_id": instance_id,
                    "timestamp": now
                }),
            )
            .await?;
        Ok(())
    }

    pub(crate) async fn mark_instance_applied(&self, instance_id: InstanceId) -> Result<()> {
        self.kernel.control.registry.mark_applied(instance_id).await;
        let instance = self
            .kernel
            .control
            .registry
            .find_instance(instance_id)
            .await
            .ok_or_else(|| Error::new(FailureCode::ServiceNotFound, instance_id.to_string()))?;
        self.kernel
            .persistence
            .kv
            .put_entity(
                "service_instances",
                &instance_id.to_string(),
                serde_json::to_value(Self::instance_entity(&instance)).unwrap_or_default(),
            )
            .await?;
        Ok(())
    }

    pub(crate) async fn remove_definition_projection(&self, service_name: &str) -> Result<()> {
        self.kernel
            .persistence
            .kv
            .delete_entity("service_definitions", service_name)
            .await?;
        Ok(())
    }

    pub(crate) async fn upsert_definition_projection(
        &self,
        definition: &ServiceDefinition,
    ) -> Result<()> {
        let entity = ServiceDefinitionEntity::from(definition);
        self.kernel
            .persistence
            .kv
            .put_entity(
                "service_definitions",
                &definition.service_name,
                serde_json::to_value(entity).unwrap_or_default(),
            )
            .await?;
        Ok(())
    }

    async fn remove_instance_from_session_relations(&self, instance_id: InstanceId) -> Result<()> {
        let now = chrono::Utc::now().timestamp();
        for (key, _) in self
            .kernel
            .persistence
            .kv
            .get_all_relations_async("session_services")
            .await?
        {
            let mut complete = false;
            for _ in 0..3 {
                let Some(value) = self
                    .kernel
                    .persistence
                    .kv
                    .get_relation("session_services", &key)
                    .await?
                else {
                    complete = true;
                    break;
                };
                let mut relation: SessionServiceRelation =
                    serde_json::from_value(value).map_err(|error| {
                        Error::new(
                            FailureCode::Internal,
                            format!(
                            "Session service relation deserialization failed for {key}: {error}"
                        ),
                        )
                    })?;
                let expected_version = relation.version;
                let previous_len = relation.services.len();
                relation
                    .services
                    .retain(|item| item.instance_id != instance_id);
                if relation.services.len() == previous_len {
                    complete = true;
                    break;
                }
                relation.updated_at = now;
                relation.version += 1;
                match self
                    .kernel
                    .persistence
                    .kv
                    .compare_and_put_relation(
                        "session_services",
                        &key,
                        Some(expected_version),
                        serde_json::to_value(relation).unwrap_or_default(),
                    )
                    .await
                {
                    Ok(()) => {
                        complete = true;
                        break;
                    }
                    Err(KvError::Conflict(_)) => continue,
                    Err(error) => return Err(Error::from(error)),
                }
            }
            if !complete {
                return Err(Error::from(KvError::Conflict(format!(
                    "session service relation conflict after retries: session_key={key}"
                ))));
            }
        }

        for (key, _) in self
            .kernel
            .persistence
            .kv
            .get_all_relations_async("session_tools")
            .await?
        {
            let mut complete = false;
            for _ in 0..3 {
                let Some(value) = self
                    .kernel
                    .persistence
                    .kv
                    .get_relation("session_tools", &key)
                    .await?
                else {
                    complete = true;
                    break;
                };
                let mut relation: SessionToolVisibility =
                    serde_json::from_value(value).map_err(|error| {
                        Error::new(
                            FailureCode::Internal,
                            format!(
                                "Session tool relation deserialization failed for {key}: {error}"
                            ),
                        )
                    })?;
                let expected_version = relation.version;
                let previous_len = relation.tools.len();
                relation
                    .tools
                    .retain(|item| item.instance_id != instance_id);
                if relation.tools.len() == previous_len {
                    complete = true;
                    break;
                }
                relation.updated_at = now;
                relation.version += 1;
                match self
                    .kernel
                    .persistence
                    .kv
                    .compare_and_put_relation(
                        "session_tools",
                        &key,
                        Some(expected_version),
                        serde_json::to_value(relation).unwrap_or_default(),
                    )
                    .await
                {
                    Ok(()) => {
                        complete = true;
                        break;
                    }
                    Err(KvError::Conflict(_)) => continue,
                    Err(error) => return Err(Error::from(error)),
                }
            }
            if !complete {
                return Err(Error::from(KvError::Conflict(format!(
                    "session tool relation conflict after retries: session_key={key}"
                ))));
            }
        }
        Ok(())
    }

    async fn remove_instance_owned_states(&self, instance_id: InstanceId) -> Result<()> {
        for (state_type, matches_instance) in [
            (
                "context_tool_visibility",
                Self::context_visibility_matches_instance
                    as fn(&serde_json::Value, InstanceId) -> Result<bool>,
            ),
            ("tool_preferences", Self::tool_preference_matches_instance),
            ("tool_routes", Self::tool_route_matches_instance),
            ("prompt_routes", Self::prompt_override_matches_instance),
            ("resource_routes", Self::resource_override_matches_instance),
            (
                "resource_template_routes",
                Self::resource_template_override_matches_instance,
            ),
        ] {
            for (key, value) in self
                .kernel
                .persistence
                .kv
                .get_all_states_async(state_type)
                .await?
            {
                if matches_instance(&value, instance_id)? {
                    self.kernel
                        .persistence
                        .kv
                        .delete_state(state_type, &key)
                        .await?;
                }
            }
        }
        Ok(())
    }

    fn context_visibility_matches_instance(
        value: &serde_json::Value,
        instance_id: InstanceId,
    ) -> Result<bool> {
        let state: ContextToolVisibilityState =
            serde_json::from_value(value.clone()).map_err(|error| {
                Error::new(
                    FailureCode::Internal,
                    format!("Context tool visibility deserialization failed: {error}"),
                )
            })?;
        Ok(state.instance_id == instance_id)
    }

    fn tool_preference_matches_instance(
        value: &serde_json::Value,
        instance_id: InstanceId,
    ) -> Result<bool> {
        let state: ToolPreferenceState =
            serde_json::from_value(value.clone()).map_err(|error| {
                Error::new(
                    FailureCode::Internal,
                    format!("Tool preference deserialization failed: {error}"),
                )
            })?;
        Ok(state.instance_id == instance_id)
    }

    fn tool_route_matches_instance(
        value: &serde_json::Value,
        instance_id: InstanceId,
    ) -> Result<bool> {
        let state: ToolRouteRule = serde_json::from_value(value.clone()).map_err(|error| {
            Error::new(
                FailureCode::Internal,
                format!("Tool route deserialization failed: {error}"),
            )
        })?;
        Ok(state.instance_id == instance_id)
    }

    fn prompt_override_matches_instance(
        value: &serde_json::Value,
        instance_id: InstanceId,
    ) -> Result<bool> {
        Self::weak_override_matches_instance(value, instance_id)
    }

    fn resource_override_matches_instance(
        value: &serde_json::Value,
        instance_id: InstanceId,
    ) -> Result<bool> {
        Self::weak_override_matches_instance(value, instance_id)
    }

    fn resource_template_override_matches_instance(
        value: &serde_json::Value,
        instance_id: InstanceId,
    ) -> Result<bool> {
        Self::weak_override_matches_instance(value, instance_id)
    }

    fn weak_override_matches_instance(
        value: &serde_json::Value,
        instance_id: InstanceId,
    ) -> Result<bool> {
        let Some(value_id) = value
            .get("instance_id")
            .and_then(serde_json::Value::as_str)
            .and_then(|value| value.parse::<InstanceId>().ok())
        else {
            // These three route state types intentionally use a weak
            // ownership check.  A corrupt unrelated entry must not prevent
            // the rest of instance removal from being cleaned up; without a
            // valid owner it is deterministically treated as not owned.
            return Ok(false);
        };
        Ok(value_id == instance_id)
    }

    fn instance_entity(instance: &ServiceInstance) -> ServiceInstanceEntity {
        ServiceInstanceEntity {
            instance_id: instance.instance_id,
            service_name: instance.service_name.clone(),
            scope: instance.scope.clone(),
            transport: instance.transport.clone(),
            url: instance.url.clone(),
            command: instance.command.clone(),
            effective_config: instance.effective_config.clone(),
            config_revision: instance.config_revision,
            applied_config_revision: instance.applied_config_revision,
            added_time: instance.added_time,
        }
    }

    fn instance_tool_key(instance_id: InstanceId, tool_name: &str) -> String {
        format!("{instance_id}:{tool_name}")
    }

    fn tool_content_hash(instance_id: InstanceId, tool: &ToolInfo) -> String {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        instance_id.hash(&mut hasher);
        tool.name.hash(&mut hasher);
        tool.description.hash(&mut hasher);
        serde_json::to_string(&tool.input_schema)
            .unwrap_or_default()
            .hash(&mut hasher);
        serde_json::to_string(&tool.output_schema)
            .unwrap_or_default()
            .hash(&mut hasher);
        serde_json::to_string(&tool.annotations)
            .unwrap_or_default()
            .hash(&mut hasher);
        serde_json::to_string(&tool.meta)
            .unwrap_or_default()
            .hash(&mut hasher);
        format!("{:016x}", hasher.finish())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::ServiceInstanceKey;

    #[test]
    fn malformed_weak_override_entries_are_ignored() {
        let instance_id = ServiceInstanceKey::new("svc", ScopeRef::Store).instance_id();

        assert!(!MCPStore::prompt_override_matches_instance(
            &serde_json::json!({"instance_id": "not-an-instance-id"}),
            instance_id,
        )
        .unwrap());
        assert!(!MCPStore::resource_override_matches_instance(
            &serde_json::json!({"unexpected": true}),
            instance_id,
        )
        .unwrap());
        assert!(!MCPStore::resource_template_override_matches_instance(
            &serde_json::json!({"instance_id": null}),
            instance_id,
        )
        .unwrap());
    }

    #[test]
    fn weak_override_entries_with_valid_owner_are_removed() {
        let instance_id = ServiceInstanceKey::new("svc", ScopeRef::Store).instance_id();
        let value = serde_json::json!({"instance_id": instance_id.to_string()});

        assert!(MCPStore::prompt_override_matches_instance(&value, instance_id).unwrap());
        assert!(MCPStore::resource_override_matches_instance(&value, instance_id).unwrap());
        assert!(
            MCPStore::resource_template_override_matches_instance(&value, instance_id).unwrap()
        );
    }
}
