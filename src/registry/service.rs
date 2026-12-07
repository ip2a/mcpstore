use std::collections::HashMap;

use crate::identity::{InstanceId, ScopeRef, ServiceInstanceKey};
use crate::registry::{ServiceDefinition, ServiceInstance, ServiceRegistry};

impl ServiceRegistry {
    /// Advance the membership epoch. Called only after the membership set
    /// actually changed (never on in-place instance updates).
    pub(in crate::registry) fn bump_membership(&self) {
        self.membership_epoch.send_modify(|epoch| *epoch = epoch.wrapping_add(1));
    }

    pub async fn register_definition(&self, definition: ServiceDefinition) {
        self.definitions
            .write()
            .await
            .insert(definition.service_name.clone(), definition);
    }

    pub async fn unregister_definition(&self, service_name: &str) -> Vec<InstanceId> {
        self.definitions.write().await.remove(service_name);
        let instance_ids = self
            .instances
            .read()
            .await
            .values()
            .filter(|instance| instance.service_name == service_name)
            .map(|instance| instance.instance_id)
            .collect::<Vec<_>>();
        for instance_id in &instance_ids {
            self.unregister_instance(*instance_id).await;
        }
        instance_ids
    }

    pub async fn find_definition(&self, service_name: &str) -> Option<ServiceDefinition> {
        self.definitions.read().await.get(service_name).cloned()
    }

    pub async fn list_definitions(&self) -> Vec<ServiceDefinition> {
        self.definitions.read().await.values().cloned().collect()
    }

    pub async fn register_instance(&self, instance: ServiceInstance) {
        let instance_id = instance.instance_id;
        let key = instance.key();
        let scope = instance.scope.clone();

        // Replacing an existing instance (same instance_id, e.g. a tool-list
        // refresh or config update) is not a membership change — only a new
        // member advances the epoch.
        let is_new_member = self
            .instances
            .write()
            .await
            .insert(instance_id, instance)
            .is_none();
        self.instance_index.write().await.insert(key, instance_id);

        if let ScopeRef::Agent { agent_id } = scope {
            let mut index = self.agent_index.write().await;
            let instances = index.entry(agent_id).or_default();
            if !instances.contains(&instance_id) {
                instances.push(instance_id);
            }
        }

        if is_new_member {
            self.bump_membership();
        }
    }

    pub async fn unregister_instance(&self, instance_id: InstanceId) {
        let Some(instance) = self.instances.write().await.remove(&instance_id) else {
            return;
        };
        self.instance_index.write().await.remove(&instance.key());
        if let ScopeRef::Agent { agent_id } = instance.scope {
            let mut index = self.agent_index.write().await;
            if let Some(instances) = index.get_mut(&agent_id) {
                instances.retain(|candidate| *candidate != instance_id);
                if instances.is_empty() {
                    index.remove(&agent_id);
                }
            }
        }
        self.bump_membership();
    }

    pub async fn find_instance(&self, instance_id: InstanceId) -> Option<ServiceInstance> {
        self.instances.read().await.get(&instance_id).cloned()
    }

    pub async fn find_instance_by_key(
        &self,
        service_name: &str,
        scope: &ScopeRef,
    ) -> Option<ServiceInstance> {
        let key = ServiceInstanceKey::new(service_name, scope.clone());
        let instance_id = self.instance_index.read().await.get(&key).copied()?;
        self.find_instance(instance_id).await
    }

    pub async fn instance_id(&self, service_name: &str, scope: &ScopeRef) -> Option<InstanceId> {
        let key = ServiceInstanceKey::new(service_name, scope.clone());
        self.instance_index.read().await.get(&key).copied()
    }

    pub async fn list_instances(&self) -> Vec<ServiceInstance> {
        self.instances.read().await.values().cloned().collect()
    }

    pub async fn mark_applied(&self, instance_id: InstanceId) {
        if let Some(instance) = self.instances.write().await.get_mut(&instance_id) {
            instance.applied_config_revision = Some(instance.config_revision);
        }
    }

    /// Replace the whole read view atomically: rebuild indexes from the inputs,
    /// then swap all four tables under their write guards. Concurrent readers
    /// block only for the pointer moves and never see an empty or half-swapped
    /// registry. Hydration/reconcile path only — per-key writes keep using
    /// register/unregister.
    ///
    /// Lock order matches the existing writers (instances → instance_index →
    /// agent_index → definitions). Readers must never hold two table guards at
    /// once (current readers take at most one).
    pub async fn swap_all(
        &self,
        definitions: HashMap<String, ServiceDefinition>,
        instances: Vec<ServiceInstance>,
    ) {
        let mut instance_map = HashMap::with_capacity(instances.len());
        let mut instance_index = HashMap::with_capacity(instances.len());
        let mut agent_index: HashMap<String, Vec<InstanceId>> = HashMap::new();
        for instance in instances {
            let instance_id = instance.instance_id;
            let key = instance.key();
            if let ScopeRef::Agent { agent_id } = &instance.scope {
                agent_index
                    .entry(agent_id.clone())
                    .or_default()
                    .push(instance_id);
            }
            instance_index.insert(key, instance_id);
            instance_map.insert(instance_id, instance);
        }

        let mut definitions_guard = self.definitions.write().await;
        let mut instances_guard = self.instances.write().await;
        let mut key_index_guard = self.instance_index.write().await;
        let mut agent_guard = self.agent_index.write().await;
        // Membership = the instance-id set. The reconcile/hydration path runs
        // periodically, so only a real set change advances the epoch.
        let membership_changed = instances_guard.len() != instance_map.len()
            || instances_guard
                .keys()
                .any(|id| !instance_map.contains_key(id));
        *definitions_guard = definitions;
        *instances_guard = instance_map;
        *key_index_guard = instance_index;
        *agent_guard = agent_index;
        if membership_changed {
            self.bump_membership();
        }
    }
}
