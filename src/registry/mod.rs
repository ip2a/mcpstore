//! MCPStore Service Registry
//!
//! Hot-path module for service registration, discovery, and tool resolution.
//! Replaces Python core/registry/ (10,905 lines) with Rust-native:
//! - HashMap + RwLock for in-memory lookups
//! - Tool resolution by name or service
//! - Scope resolution (store-wide vs agent-specific)
//!
//! P1 priority. This is the highest-traffic data structure in MCPStore.

mod models;
pub mod scope;
pub mod service;
#[cfg(test)]
mod tests;
pub mod tool;

pub use models::{
    AgentInfo, ConfigRevision, ScopeSummary, ServiceDefinition, ServiceInstance,
    ServiceListProjection, ServiceRegistry, ToolInfo,
};

impl ServiceRegistry {
    pub async fn clear(&self) {
        self.definitions.write().await.clear();
        let had_members = {
            let mut instances = self.instances.write().await;
            let had_members = !instances.is_empty();
            instances.clear();
            had_members
        };
        self.instance_index.write().await.clear();
        self.agent_index.write().await.clear();
        if had_members {
            self.bump_membership();
        }
    }

    /// Subscribe to registry membership changes (the instance-id set).
    /// Positioned at the current epoch; `changed().await` fires only when the
    /// membership set actually changed — not on in-place instance updates
    /// (tool refreshes, config revisions, mark_applied).
    pub fn subscribe_membership(&self) -> tokio::sync::watch::Receiver<u64> {
        self.membership_epoch.subscribe()
    }
}
