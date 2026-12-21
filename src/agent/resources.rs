use crate::agent::models::insert_instance_identity;
use crate::routing::resources::apply_resource;
use crate::store::prelude::*;
impl MCPStore {
    pub async fn list_resources_scoped(&self, scope: &ScopeRef) -> Result<Vec<serde_json::Value>> {
        Ok(self.collect_scope_resources_scoped(scope).await?.entries)
    }

    /// Scope-wide resource catalog with skip accounting. A non-empty
    /// `skipped_services` means the page is partial — gateway discovery
    /// sampling refuses to publish it as a complete catalog.
    pub async fn list_resources_scoped_page(
        &self,
        scope: &ScopeRef,
    ) -> Result<ScopedCatalogPage<serde_json::Value>> {
        self.collect_scope_resources_scoped(scope).await
    }

    pub async fn list_resources_for_instance(
        &self,
        instance_id: InstanceId,
    ) -> Result<Vec<serde_json::Value>> {
        let instance = self.require_instance(instance_id).await?;
        let mut resources = self.list_resources(instance_id).await?;
        resources.sort_by(|left, right| left.uri.cmp(&right.uri));
        let uris: Vec<String> = resources
            .iter()
            .map(|resource| resource.uri.clone())
            .collect();
        // One batched read for the whole set — never one KV read per resource.
        let routes = self
            .enabled_resource_routes_for_uris(instance_id, &uris)
            .await?;
        let mut out = Vec::with_capacity(resources.len());
        for resource in resources {
            let Some(mut value) = apply_resource(routes.get(&resource.uri), &resource)? else {
                continue;
            };
            insert_instance_identity(
                &mut value,
                instance_id,
                &instance.service_name,
                &instance.scope,
            );
            out.push(value);
        }
        Ok(out)
    }

    /// Scope-view resource catalog in one page. A failed instance
    /// (disconnected, auth pending) is skipped — named in
    /// `skipped_services`, never blanks the page; the per-instance route
    /// stays loud.
    pub async fn list_resources_viewed(
        &self,
        view: &ScopeView,
    ) -> Result<ScopedCatalogPage<serde_json::Value>> {
        let instances = self.list_view_instances(view).await?;
        let mut entries = Vec::new();
        let mut skipped_services = Vec::new();
        for instance in &instances {
            match self.list_resources_for_instance(instance.instance_id).await {
                Ok(instance_resources) => entries.extend(instance_resources),
                // A category the upstream does not support is an empty page,
                // not a failed listing: the capability is a permanent fact of
                // the server, while a skip is a transient failure worth
                // warning about.
                Err(error) if error.code() == FailureCode::CapabilityUnsupported => {
                    tracing::debug!(
                        service = %instance.service_name,
                        "scope resource catalog answered empty: the instance does not support \
                         resources"
                    );
                }
                Err(error) => {
                    skipped_services.push(instance.service_name.clone());
                    tracing::warn!(
                        %error,
                        service = %instance.service_name,
                        "scope resource catalog skipped a failed instance"
                    );
                }
            }
        }
        entries.sort_by(|left, right| {
            left.get("service_name")
                .and_then(serde_json::Value::as_str)
                .cmp(
                    &right
                        .get("service_name")
                        .and_then(serde_json::Value::as_str),
                )
                .then_with(|| {
                    left.get("uri")
                        .and_then(serde_json::Value::as_str)
                        .cmp(&right.get("uri").and_then(serde_json::Value::as_str))
                })
        });
        Ok(ScopedCatalogPage {
            entries,
            skipped_services,
        })
    }

    pub async fn list_resource_templates_scoped(
        &self,
        scope: &ScopeRef,
    ) -> Result<Vec<serde_json::Value>> {
        Ok(self
            .collect_scope_resource_templates_scoped(scope)
            .await?
            .entries)
    }

    pub async fn list_resource_templates_scoped_page(
        &self,
        scope: &ScopeRef,
    ) -> Result<ScopedCatalogPage<serde_json::Value>> {
        self.collect_scope_resource_templates_scoped(scope).await
    }

    pub async fn list_resource_templates_for_instance(
        &self,
        instance_id: InstanceId,
    ) -> Result<Vec<serde_json::Value>> {
        let instance = self.require_instance(instance_id).await?;
        let mut templates = self.list_resource_templates(instance_id).await?;
        templates.sort_by(|left, right| left.uri_template.cmp(&right.uri_template));
        let keys: Vec<String> = templates
            .iter()
            .map(|template| template.uri_template.clone())
            .collect();
        // One batched read for the whole set — never one KV read per template.
        let routes = self
            .enabled_resource_template_routes_for_keys(instance_id, &keys)
            .await?;
        let mut out = Vec::with_capacity(templates.len());
        for template in templates {
            let Some(mut value) = apply_resource(routes.get(&template.uri_template), &template)?
            else {
                continue;
            };
            insert_instance_identity(
                &mut value,
                instance_id,
                &instance.service_name,
                &instance.scope,
            );
            out.push(value);
        }
        Ok(out)
    }

    pub async fn read_resource_scoped(
        &self,
        instance_id: InstanceId,
        uri: &str,
    ) -> Result<serde_json::Value> {
        self.read_resource_scoped_inner(instance_id, uri, None)
            .await
    }

    /// Gateway variant that correlates the upstream request and raw frames.
    pub async fn read_resource_scoped_with_trace(
        &self,
        instance_id: InstanceId,
        uri: &str,
        trace: std::sync::Arc<crate::telemetry::CallTrace>,
    ) -> Result<serde_json::Value> {
        self.read_resource_scoped_inner(instance_id, uri, Some(trace))
            .await
    }

    /// Read a concrete URI that one of the instance's listed resource
    /// templates matches. Which template a URI belongs to is the caller's
    /// decision; the store checks that the instance declares the template and
    /// that its route is enabled, then reads the URI as given.
    pub async fn read_resource_of_template_scoped_with_trace(
        &self,
        instance_id: InstanceId,
        uri_template: &str,
        uri: &str,
        trace: std::sync::Arc<crate::telemetry::CallTrace>,
    ) -> Result<serde_json::Value> {
        self.require_instance(instance_id).await?;
        self.ensure_instance_connected(instance_id).await?;
        let declared = self
            .list_resource_templates(instance_id)
            .await?
            .iter()
            .any(|template| template.uri_template == uri_template);
        if !declared {
            return Err(crate::Error::new(
                FailureCode::Internal,
                format!("Resource template '{uri_template}' not found in instance '{instance_id}'"),
            ));
        }
        if self
            .load_resource_template_route(instance_id, uri_template)
            .await?
            .is_some_and(|rule| rule.common.enabled == Some(false))
        {
            return Err(crate::Error::new(
                FailureCode::Internal,
                format!(
                    "Resource template '{uri_template}' is disabled in instance '{instance_id}'"
                ),
            ));
        }
        self.read_resource_traced(instance_id, uri, Some(trace))
            .await
    }

    async fn read_resource_scoped_inner(
        &self,
        instance_id: InstanceId,
        uri: &str,
        trace: Option<std::sync::Arc<crate::telemetry::CallTrace>>,
    ) -> Result<serde_json::Value> {
        self.require_instance(instance_id).await?;
        // Execution surface: connect on demand BEFORE resolving the original
        // key — list_resources is side-effect free now and answers
        // NotConnected for a disconnected instance.
        self.ensure_instance_connected(instance_id).await?;
        let raw_uris: Vec<String> = self
            .list_resources(instance_id)
            .await?
            .into_iter()
            .map(|resource| resource.uri)
            .collect();
        let original = self
            .ensure_original_key_for_component(
                crate::routing::ComponentKind::Resource,
                instance_id,
                uri,
                &raw_uris,
            )
            .await?;
        if self
            .load_resource_route(instance_id, &original)
            .await?
            .is_some_and(|rule| rule.common.enabled == Some(false))
        {
            return Err(crate::Error::new(
                FailureCode::Internal,
                format!("Resource '{uri}' is disabled in instance '{instance_id}'"),
            ));
        }
        self.read_resource_traced(instance_id, &original, trace)
            .await
    }
}
