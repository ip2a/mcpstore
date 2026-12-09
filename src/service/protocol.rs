use crate::store::prelude::*;
use crate::transport::{McpCompletion, McpCompletionRequest, McpServerMetadata};

impl MCPStore {
    /// Read view: `None` while the instance is connecting or disconnected.
    pub async fn mcp_server_metadata(
        &self,
        instance_id: InstanceId,
    ) -> Result<Option<McpServerMetadata>> {
        self.require_instance(instance_id).await?;
        self.kernel
            .execution
            .pool
            .server_metadata_without_waiting(instance_id)
            .await
    }

    pub async fn complete_mcp_argument(
        &self,
        instance_id: InstanceId,
        request: McpCompletionRequest,
    ) -> Result<McpCompletion> {
        self.ensure_instance_connected(instance_id).await?;
        self.kernel
            .execution
            .pool
            .complete(instance_id, request)
            .await
    }

    pub async fn subscribe_resource_updates(
        &self,
        instance_id: InstanceId,
        uri: &str,
    ) -> Result<()> {
        self.ensure_instance_connected(instance_id).await?;
        self.kernel
            .execution
            .pool
            .subscribe_resource(instance_id, uri)
            .await
    }

    pub async fn unsubscribe_resource_updates(
        &self,
        instance_id: InstanceId,
        uri: &str,
    ) -> Result<()> {
        self.ensure_instance_connected(instance_id).await?;
        self.kernel
            .execution
            .pool
            .unsubscribe_resource(instance_id, uri)
            .await
    }
}
