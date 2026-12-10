use std::collections::HashMap;

use crate::registry::ServiceListProjection;
use crate::routing::ServiceRouteRule;
use crate::store::prelude::*;

impl MCPStore {
    pub async fn list_services(&self) -> Result<Vec<serde_json::Value>> {
        self.list_services_projected(ServiceListProjection::FULL)
            .await
    }

    pub async fn list_services_scoped(&self, scope: &ScopeRef) -> Result<Vec<serde_json::Value>> {
        self.list_services_scoped_projected(scope, ServiceListProjection::FULL)
            .await
    }

    pub async fn list_services_projected(
        &self,
        projection: ServiceListProjection,
    ) -> Result<Vec<serde_json::Value>> {
        let instances = self.list_instances().await;
        self.enrich_services(instances, projection).await
    }

    pub async fn list_services_scoped_projected(
        &self,
        scope: &ScopeRef,
        projection: ServiceListProjection,
    ) -> Result<Vec<serde_json::Value>> {
        let instances = self.list_scope_instances(scope).await?;
        self.enrich_services(instances, projection).await
    }

    /// One route map for the whole list — cards must not N+1 `/service_route`.
    async fn enrich_services(
        &self,
        instances: Vec<ServiceInstance>,
        projection: ServiceListProjection,
    ) -> Result<Vec<serde_json::Value>> {
        let routes: HashMap<InstanceId, ServiceRouteRule> = self
            .list_service_routes_lenient()
            .await?
            .into_iter()
            .map(|rule| (rule.instance_id, rule))
            .collect();
        let mut services = Vec::with_capacity(instances.len());
        // One process sweep for the whole list (query-time CPU/RSS sampling
        // is memoized, so this stays cheap).
        let instance_ids: Vec<InstanceId> = instances.iter().map(|i| i.instance_id).collect();
        let process_by_instance = self
            .kernel
            .execution
            .pool
            .process_resources_many(&instance_ids)
            .await;
        for instance in instances {
            let route_rule = routes.get(&instance.instance_id);
            let process = process_by_instance.get(&instance.instance_id);
            services.push(
                self.enrich_service(instance, route_rule, projection, process)
                    .await?,
            );
        }
        Ok(services)
    }

    async fn enrich_service(
        &self,
        instance: ServiceInstance,
        route_rule: Option<&ServiceRouteRule>,
        projection: ServiceListProjection,
        process: Option<&crate::health::process_monitor::ProcessResourceSample>,
    ) -> Result<serde_json::Value> {
        let instance_id = instance.instance_id;
        let service_name = instance.service_name.clone();
        let tool_count = instance.tools.len();
        let config_description = instance
            .effective_config
            .get("description")
            .and_then(|value| value.as_str())
            .map(str::to_string);
        let state = self.service_state_entry(instance_id).await?;
        // The instance is already in hand — read the pool directly. Going through
        // `mcp_server_metadata` would re-fetch the instance for every row and can
        // even trigger a full registry rebuild via `require_instance`.
        let mcp = self
            .kernel
            .execution
            .pool
            .server_metadata_without_waiting(instance_id)
            .await?;
        let mut value = serde_json::to_value(&instance)
            .map_err(|error| Error::new(FailureCode::Internal, error.to_string()))?;
        if let serde_json::Value::Object(object) = &mut value {
            object.insert("tool_count".to_string(), serde_json::json!(tool_count));
            object.insert(
                "state".to_string(),
                serde_json::to_value(state)
                    .map_err(|error| Error::new(FailureCode::Internal, error.to_string()))?,
            );
            // Same as service_info_scoped: list cards need mcp.serverInfo.icons.
            object.insert(
                "mcp".to_string(),
                serde_json::to_value(mcp)
                    .map_err(|error| Error::new(FailureCode::Internal, error.to_string()))?,
            );
            if let Some(process) = process {
                object.insert(
                    "process".to_string(),
                    serde_json::to_value(process)
                        .map_err(|error| Error::new(FailureCode::Internal, error.to_string()))?,
                );
            }
            apply_list_projection(
                object,
                &service_name,
                config_description.as_deref(),
                route_rule,
            );
            if projection.summary {
                // Opt-in slim payload: strip the heavy fields the caller did not ask back.
                if !projection.include_tools {
                    object.remove("tools");
                }
                if !projection.include_config {
                    object.remove("effective_config");
                }
            }
        }
        Ok(value)
    }

    pub async fn list_service_entries_scoped(
        &self,
        scope: &ScopeRef,
    ) -> Result<Vec<ScopedServiceEntry>> {
        let instances = self.list_scope_instances(scope).await?;
        let mut services = Vec::with_capacity(instances.len());
        for instance in instances {
            let state = self.service_state_entry(instance.instance_id).await?;
            services.push(ScopedServiceEntry {
                tool_count: instance.tools.len(),
                instance,
                state,
            });
        }
        Ok(services)
    }

    pub async fn service_info_scoped(&self, instance_id: InstanceId) -> Result<serde_json::Value> {
        let instance = self
            .kernel
            .control
            .registry
            .find_instance(instance_id)
            .await
            .ok_or_else(|| Error::new(FailureCode::ServiceNotFound, instance_id.to_string()))?;
        let route_rule = self.get_service_route(instance_id).await?;
        let process = self
            .kernel
            .execution
            .pool
            .process_resources(instance_id)
            .await;
        self.enrich_service(
            instance,
            route_rule.as_ref(),
            ServiceListProjection::FULL,
            process.as_ref(),
        )
        .await
    }

    /// List services by read view: All aggregates all (`list_services`); Store/Agent pass through to `list_services_scoped`.
    pub async fn list_services_viewed(&self, view: &ScopeView) -> Result<Vec<serde_json::Value>> {
        self.list_services_viewed_projected(view, ServiceListProjection::FULL)
            .await
    }

    /// Same as `list_services_viewed` with a payload-width projection.
    pub async fn list_services_viewed_projected(
        &self,
        view: &ScopeView,
        projection: ServiceListProjection,
    ) -> Result<Vec<serde_json::Value>> {
        match view {
            ScopeView::All => self.list_services_projected(projection).await,
            ScopeView::Store => {
                self.list_services_scoped_projected(&ScopeRef::Store, projection)
                    .await
            }
            ScopeView::Agent { agent_id } => {
                self.list_services_scoped_projected(
                    &ScopeRef::Agent {
                        agent_id: agent_id.clone(),
                    },
                    projection,
                )
                .await
            }
        }
    }
}

/// Card contract fields: always present so the list UI never fans out to `/service_route`.
fn apply_list_projection(
    object: &mut serde_json::Map<String, serde_json::Value>,
    service_name: &str,
    config_description: Option<&str>,
    route_rule: Option<&ServiceRouteRule>,
) {
    let display_name = route_rule
        .and_then(|rule| rule.common.display_name.as_deref())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(service_name);
    object.insert(
        "display_name".to_string(),
        serde_json::Value::String(display_name.to_string()),
    );

    let description = route_rule
        .and_then(|rule| rule.common.description.as_deref())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or(config_description)
        .unwrap_or("");
    object.insert(
        "description".to_string(),
        serde_json::Value::String(description.to_string()),
    );

    if let Some(icons) = route_rule.and_then(|rule| rule.common.icons.clone()) {
        object.insert("icons".to_string(), icons);
    }
}
