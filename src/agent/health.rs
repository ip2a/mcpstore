use crate::state::{ReadinessStatus, ServiceState};
use crate::store::prelude::*;

impl MCPStore {
    pub async fn service_state(&self, instance_id: InstanceId) -> Result<serde_json::Value> {
        let state = self.service_state_entry(instance_id).await?;
        let mut value = serde_json::to_value(state).map_err(|error| {
            Error::new(
                FailureCode::Internal,
                format!("Service state serialization failed: {error}"),
            )
        })?;
        // Live stdio process usage (CPU/RSS/uptime of the process tree).
        // Absent for HTTP services and exited processes — never persisted.
        if let Some(process) = self
            .kernel
            .execution
            .pool
            .process_resources(instance_id)
            .await
        {
            if let serde_json::Value::Object(object) = &mut value {
                object.insert(
                    "process".to_string(),
                    serde_json::to_value(process).map_err(|error| {
                        Error::new(
                            FailureCode::Internal,
                            format!("Process resource serialization failed: {error}"),
                        )
                    })?,
                );
            }
        }
        Ok(value)
    }

    pub async fn service_state_entry(&self, instance_id: InstanceId) -> Result<ServiceState> {
        self.kernel
            .control
            .state
            .get_display(instance_id)
            .await?
            .ok_or_else(|| Error::new(FailureCode::ServiceNotFound, instance_id.to_string()))
    }

    pub async fn check_instances(&self, instance_ids: &[InstanceId]) -> Result<Vec<ServiceState>> {
        let mut states = Vec::with_capacity(instance_ids.len());
        for instance_id in instance_ids {
            states.push(self.health_check(*instance_id).await?);
        }
        Ok(states)
    }

    pub async fn wait_instance_ready(
        &self,
        instance_id: InstanceId,
        timeout: std::time::Duration,
    ) -> Result<ServiceState> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let state = self.health_check(instance_id).await?;
            if state.readiness.status == ReadinessStatus::Ready {
                return Ok(state);
            }
            if !self.kernel.execution.pool.is_connected(instance_id).await {
                match self.ensure_instance_connected(instance_id).await {
                    Ok(()) => continue,
                    Err(_) if tokio::time::Instant::now() < deadline => {
                        tokio::time::sleep(Self::retry_poll_interval(&state)).await;
                        continue;
                    }
                    Err(_) => {}
                }
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(Error::new(FailureCode::Internal, format!(
                    "Wait for instance ready timed out: {instance_id} (service={}, scope={:?}, readiness={:?}, error={})",
                    state.service_name,
                    state.scope,
                    state.readiness.reason,
                    state
                        .failure
                        .as_ref()
                        .map(|failure| failure.message.as_str())
                        .unwrap_or("none"),
                )));
            }
            tokio::time::sleep(Self::retry_poll_interval(&state)).await;
        }
    }
}
