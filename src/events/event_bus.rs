use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{broadcast, RwLock};

use crate::events::bus::{EventHandler, EventHistory, SubscriberMap};
use crate::events::Event;

/// How long a `wait=true` publish may wait across its WHOLE handler fan-out
/// (one shared bound, not one per subscriber). The publisher (state
/// transitions, teardown sequences) must never be hostage to a stalled
/// subscriber: past this bound the handlers keep running detached — their
/// tasks are not aborted, so they can never be killed mid-write — and the
/// publish proceeds in order.
const HANDLER_WAIT: Duration = Duration::from_secs(1);

/// Core event bus using tokio async primitives.
#[derive(Clone)]
pub struct EventBus {
    subscribers: Arc<RwLock<SubscriberMap>>,
    history: Option<Arc<RwLock<EventHistory>>>,
    history_capacity: Option<usize>,
    critical_events: HashSet<String>,
    handler_timeout: Option<Duration>,
    broadcast: broadcast::Sender<Event>,
}

impl EventBus {
    pub fn new() -> Self {
        Self {
            subscribers: Arc::new(RwLock::new(SubscriberMap::new())),
            history: None,
            history_capacity: None,
            critical_events: HashSet::new(),
            handler_timeout: None,
            broadcast: broadcast::channel(1_024).0,
        }
    }

    pub fn with_history(capacity: usize) -> Self {
        Self {
            subscribers: Arc::new(RwLock::new(SubscriberMap::new())),
            history: Some(Arc::new(RwLock::new(EventHistory::new(capacity)))),
            history_capacity: Some(capacity),
            critical_events: HashSet::new(),
            handler_timeout: None,
            broadcast: broadcast::channel(1_024).0,
        }
    }

    /// Subscribe to an event type with a priority.
    pub async fn subscribe(
        &self,
        event_type: impl Into<String>,
        priority: i32,
        handler: Arc<dyn EventHandler>,
    ) {
        let mut subs = self.subscribers.write().await;
        subs.subscribe(event_type.into(), priority, handler);
    }

    /// Unsubscribe all handlers for an event type.
    pub async fn unsubscribe(&self, event_type: &str) {
        let mut subs = self.subscribers.write().await;
        subs.unsubscribe(event_type);
    }

    /// Subscribe to every event published after this call.
    pub fn subscribe_all(&self) -> broadcast::Receiver<Event> {
        self.broadcast.subscribe()
    }

    /// Publish an event to all matching subscribers.
    pub async fn publish(&self, event: Event, wait: bool) {
        let wait = wait || self.critical_events.contains(&event.event_type);

        let _ = self.broadcast.send(event.clone());
        if let Some(history) = &self.history {
            let mut hist = history.write().await;
            hist.push(event.clone()).await;
        }

        let subs = {
            let mut subscribers = self.subscribers.write().await;
            subscribers.retain_alive(&event.event_type);
            subscribers
                .get(&event.event_type)
                .cloned()
                .unwrap_or_default()
        };

        if subs.is_empty() {
            tracing::debug!("[EVENT] No subscribers for {}", event.event_type);
            return;
        }

        if wait {
            // Handlers already run concurrently (each is its own task); the
            // shared deadline caps the WHOLE fan-out at one bound, not one
            // bound per subscriber — three stalled subscribers used to hold
            // the publisher for three serial seconds, eating connect and
            // cleanup budgets.
            let deadline = tokio::time::Instant::now() + HANDLER_WAIT;
            for sub in subs {
                let payload = event.clone();
                let handler = sub.handler.clone();
                let timeout = self.handler_timeout;
                let handle = tokio::spawn(async move {
                    let result = if let Some(timeout) = timeout {
                        tokio::time::timeout(timeout, handler.handle(&payload)).await
                    } else {
                        let _: () = handler.handle(&payload).await;
                        Ok(())
                    };
                    if let Err(err) = result {
                        tracing::error!(
                            "[EVENT] Handler failed for {}: {:?}",
                            payload.event_type,
                            err
                        );
                    }
                });
                if tokio::time::timeout_at(deadline, handle).await.is_err() {
                    tracing::warn!(
                        "[EVENT] Handler for {} exceeded the {}s publish wait; left running detached",
                        event.event_type,
                        HANDLER_WAIT.as_secs()
                    );
                }
            }
        } else {
            for sub in subs {
                let event = event.clone();
                let handler = sub.handler.clone();
                let timeout = self.handler_timeout;
                tokio::spawn(async move {
                    let result = if let Some(timeout) = timeout {
                        tokio::time::timeout(timeout, handler.handle(&event)).await
                    } else {
                        let _: () = handler.handle(&event).await;
                        Ok(())
                    };
                    if let Err(err) = result {
                        tracing::error!(
                            "[EVENT] Handler failed for {}: {:?}",
                            event.event_type,
                            err
                        );
                    }
                });
            }
        }
    }

    /// Get recent events from history.
    pub async fn get_history(&self, count: usize) -> Vec<Event> {
        match &self.history {
            Some(history) => {
                let hist = history.read().await;
                hist.get_recent(count).await
            }
            None => Vec::new(),
        }
    }

    pub fn history_capacity(&self) -> Option<usize> {
        self.history_capacity
    }
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod stream_tests {
    use super::*;

    #[tokio::test]
    async fn subscribe_all_receives_published_event() {
        let bus = EventBus::new();
        let mut receiver = bus.subscribe_all();
        bus.publish(Event::new("test.event", serde_json::json!({})), false)
            .await;
        let event = receiver.recv().await.unwrap();
        assert_eq!(event.event_type, "test.event");
    }
}
