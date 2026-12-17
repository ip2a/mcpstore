use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use openkeyv::{AsyncChangeFeed, ChangeFeedRequest, ChangeFilter, ChangeOperation, ChangeStart};
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::kv::KvLayerManager;
use crate::store::prelude::*;
use crate::store::PanelRole;

const SERVICE_EVENTS: &str = "service_events";
const SERVICE_EVENT_FAILURES: &str = "service_event_failures";
/// Transient apply failures retry at most this many times (backoff
/// 1/2/4/8s); then the event moves to `service_event_failures` carrying its
/// last error. Deterministic rejections never retry at all.
const EVENT_MAX_ATTEMPTS: u64 = 5;

/// Transient-failure backoff for the nth failed attempt.
fn retry_delay(attempts: u64) -> Duration {
    Duration::from_secs(1u64 << attempts.saturating_sub(1).min(5)).min(Duration::from_secs(30))
}

/// Errors that can never succeed on retry: the request itself is invalid
/// against current state (unknown service, undeclared scope, malformed config
/// or event). Everything else — I/O, KV, internal — is transient.
fn is_deterministic_rejection_code(code: FailureCode) -> bool {
    matches!(
        code,
        FailureCode::InvalidInput
            | FailureCode::ServiceNotFound
            | FailureCode::ConfigInvalid
            | FailureCode::ConfigConflict
    )
}

fn is_deterministic_rejection(error: &Error) -> bool {
    is_deterministic_rejection_code(error.code())
}

/// Stamp a decided terminal outcome into a queued event value. Invariant:
/// once a decision is stamped, every consumer scan treats the event as
/// terminal — recovery only backfills the dead letter and cleans up, it never
/// re-executes the op (a replayed rejected remove_scope would delete a
/// binding the caller re-established after the rejection).
fn stamp_decided_outcome(
    value: &mut Value,
    outcome: &str,
    code: FailureCode,
    message: &str,
    attempts: u64,
    finished_unix_ms: i64,
) {
    if let Some(object) = value.as_object_mut() {
        object.insert("outcome".to_string(), serde_json::json!(outcome));
        object.insert("error_code".to_string(), serde_json::json!(code));
        object.insert("error_message".to_string(), serde_json::json!(message));
        object.insert("attempts".to_string(), serde_json::json!(attempts));
        object.insert(
            "finished_unix_ms".to_string(),
            serde_json::json!(finished_unix_ms),
        );
    }
}

impl MCPStore {
    pub(crate) async fn enqueue_service_event(
        &self,
        op: &str,
        service_name: &str,
        config: Option<&ServerConfig>,
    ) -> Result<()> {
        let mut value = serde_json::json!({
            "op": op,
            "service_name": service_name,
        });
        if let Some(config) = config {
            value["config"] = serde_json::to_value(config)
                .map_err(|error| Error::new(FailureCode::Internal, error.to_string()))?;
        }
        self.put_service_event(value).await
    }

    pub(crate) async fn put_service_event(&self, mut value: Value) -> Result<()> {
        // Store has no ChangeFeed: the consume loop can't start, writes would never execute — fail fast,
        // don't pretend success.
        if self
            .kernel
            .runtime
            .service_event_feed_failed
            .load(Ordering::Acquire)
        {
            return Err(Error::new(
                FailureCode::Internal,
                "store does not provide ChangeFeed; service events cannot be consumed".to_string(),
            ));
        }
        // Stamp enqueue time: backlog replay sorts by it, preserving the user's write order.
        if let Some(object) = value.as_object_mut() {
            object.insert(
                "enqueued_unix_ms".to_string(),
                serde_json::json!(chrono::Utc::now().timestamp_millis()),
            );
        }
        let key = uuid::Uuid::new_v4().to_string();
        self.kv().put_entity(SERVICE_EVENTS, &key, value).await?;
        // Read-your-writes: when the writer is also the executor (control panel), wait until our own event is consumed
        // before returning. Events still go through kv + the consume loop, no shortcuts. The data panel's executor is
        // elsewhere; it returns right after writing. Wait timeout is an error: either apply failed (the key is still being retried),
        // or the consume loop isn't running — in neither case should the caller see success.
        if matches!(self.kernel.runtime.panel_role, PanelRole::ControlPanel) {
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            loop {
                match self.kv().get_entity(SERVICE_EVENTS, &key).await {
                    // The event left the queue: applied, or closed with a
                    // terminal outcome. The record disambiguates — a rejection
                    // must reach the caller as the original business reason,
                    // never as a wait timeout. A failed outcome read is not
                    // "no record": re-read within the deadline, then surface
                    // the confirmation failure — never answer Ok on an
                    // unverified outcome.
                    Ok(None) => loop {
                        match self.kv().get_entity(SERVICE_EVENT_FAILURES, &key).await {
                            Ok(Some(record)) => return Err(event_outcome_error(&record)),
                            Ok(None) => return Ok(()),
                            Err(read_error) => {
                                if std::time::Instant::now() > deadline {
                                    return Err(Error::new(
                                        FailureCode::Internal,
                                        format!(
                                            "service event {key} left the queue but its outcome could not be confirmed: {read_error}"
                                        ),
                                    ));
                                }
                                tokio::time::sleep(Duration::from_millis(5)).await;
                            }
                        }
                    },
                    Ok(Some(value)) => {
                        // Applied tombstone: the op already executed, only
                        // the queue cleanup is pending — honest success.
                        if value.get("outcome").and_then(Value::as_str) == Some("applied") {
                            return Ok(());
                        }
                        // A decided rejection/exhaustion answers the initiator
                        // with the original business reason right away — the
                        // queue value itself carries the decision, even while
                        // the dead-letter backfill is still pending.
                        if matches!(
                            value.get("outcome").and_then(Value::as_str),
                            Some("rejected" | "exhausted")
                        ) {
                            return Err(event_outcome_error(&value));
                        }
                    }
                    Err(_) => {}
                }
                if std::time::Instant::now() > deadline {
                    // Still queued: honest timeout with the current progress,
                    // so a caller can tell "slow" from "failing".
                    let progress = self
                        .kv()
                        .get_entity(SERVICE_EVENTS, &key)
                        .await
                        .ok()
                        .flatten()
                        .and_then(|value| {
                            let attempts = value.get("attempts").and_then(Value::as_u64)?;
                            let last = value.get("last_error_message").and_then(Value::as_str)?;
                            Some(format!(
                                "attempt {attempts}/{EVENT_MAX_ATTEMPTS}, last error: {last}"
                            ))
                        });
                    return Err(Error::new(
                        FailureCode::Internal,
                        match progress {
                            Some(progress) => {
                                format!("service event {key} not consumed within 2s; {progress}")
                            }
                            None => format!(
                                "service event {key} not consumed within 2s: apply failed or consumer is not running"
                            ),
                        },
                    ));
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
        Ok(())
    }

    /// Only control panels on a shared store subscribe. If no tokio runtime exists at setup, defer to `load_from_config`.
    pub(crate) fn spawn_service_event_feed(self: &Arc<Self>) {
        if !matches!(self.kernel.runtime.panel_role, PanelRole::ControlPanel) {
            return;
        }
        if tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        if self
            .kernel
            .runtime
            .service_event_feed_started
            .swap(true, Ordering::AcqRel)
        {
            return;
        }
        let store = Arc::clone(self);
        tokio::spawn(async move {
            if let Err(error) = store.run_service_event_feed().await {
                tracing::error!("[STORE] service event feed stopped: {error}");
            }
            store
                .kernel
                .runtime
                .service_event_feed_started
                .store(false, Ordering::Release);
        });
    }

    pub(crate) fn spawn_service_event_feed_from_ref(&self) {
        let Some(store) = self
            .kernel
            .runtime
            .self_weak
            .get()
            .and_then(|weak| weak.upgrade())
        else {
            return;
        };
        store.spawn_service_event_feed();
    }

    async fn run_service_event_feed(&self) -> Result<()> {
        // ponytail: failed keys are rescanned every second, no extra poller.
        // Deterministic rejections and budget-exhausted events move to
        // service_event_failures (see record_event_outcome); only genuinely
        // transient failures keep retrying.
        loop {
            match self.consume_service_events().await {
                Ok(()) => {}
                Err(error) if error.message().contains("does not provide ChangeFeed") => {
                    self.kernel
                        .runtime
                        .service_event_feed_failed
                        .store(true, Ordering::Release);
                    return Err(error);
                }
                Err(error) => {
                    tracing::warn!("[STORE] service event feed resubscribe: {error}");
                }
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    async fn consume_service_events(&self) -> Result<()> {
        // Loop over store generations: a cutover (epoch changed) resolves
        // the new store, subscribes on it and drains it — never falls back
        // to the 1s retry sleep.
        loop {
            let mut snapshot = self.event_log_snapshot().await?;
            let collection =
                KvLayerManager::entity_collection_with_namespace(&self.namespace(), SERVICE_EVENTS);
            // Latest can't deliver events written before subscribing, so subscribe first, then scan existing keys.
            // For an entry seen by both, skip when the later get comes back empty.
            let mut subscription = snapshot
                .log
                .subscribe(ChangeFeedRequest {
                    start: ChangeStart::Latest,
                    filter: ChangeFilter {
                        collections: vec![collection],
                        // Put-only is a decision, not an omission: service
                        // event entities carry no TTL, so `Expired` deletes
                        // never occur on this collection, and every apply
                        // consumes its event by delete anyway.
                        operations: vec![ChangeOperation::Put],
                    },
                })
                .await
                .map_err(|error| Error::new(FailureCode::Internal, error.to_string()))?;
            self.drain_service_events().await;
            loop {
                tokio::select! {
                    change = subscription.recv() => match change {
                        Ok(Some(change)) => self.apply_service_event(&change.key).await,
                        Ok(None) => return Ok(()),
                        Err(error) => {
                            return Err(Error::new(FailureCode::Internal, error.to_string()));
                        }
                    },
                    changed = snapshot.changes.changed() => {
                        // Sender is only dropped with the store itself; a live
                        // change means cutover — resubscribe immediately.
                        changed.map_err(|_| {
                            Error::new(FailureCode::Internal, "event epoch watch closed")
                        })?;
                        tracing::debug!(
                            "[STORE] service event feed: store generation {}, resubscribing",
                            snapshot.generation
                        );
                        break;
                    }
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {
                        self.drain_service_events().await;
                    }
                }
            }
        }
    }

    async fn drain_service_events(&self) {
        let events = match self.kv().get_all_entities_async(SERVICE_EVENTS).await {
            Ok(events) => events,
            Err(error) => {
                tracing::warn!("[STORE] service event drain failed: {error}");
                return;
            }
        };
        // Sort by enqueue time: backlog replay must restore write order,
        // otherwise an add+remove pair could end up in the wrong final state.
        let mut ordered = events
            .into_iter()
            .map(|(key, value)| {
                let enqueued = value
                    .get("enqueued_unix_ms")
                    .and_then(Value::as_i64)
                    .unwrap_or(i64::MIN);
                (enqueued, key)
            })
            .collect::<Vec<_>>();
        ordered.sort();
        for (_, key) in ordered {
            self.apply_service_event(&key).await;
        }
    }

    async fn apply_service_event(&self, key: &str) {
        let value = match self.kv().get_entity(SERVICE_EVENTS, key).await {
            Ok(Some(value)) => value,
            Ok(None) => return,
            Err(error) => {
                tracing::warn!("[STORE] service event {key} unreadable: {error}");
                return;
            }
        };
        // Terminal before work: an event whose outcome is already decided —
        // success tombstone, a decision stamped into the queue value, or a
        // dead-letter record — must never execute again. A crash between the
        // outcome write and the queue delete, or a duplicate enqueue of the
        // same key, lands here; replaying the op could undo a newer operation
        // (a replayed remove_scope deleting a re-established binding).
        // Cleanup and backfill are idempotent.
        match value.get("outcome").and_then(Value::as_str) {
            Some("applied") => {
                self.cleanup_terminal_event(key).await;
                return;
            }
            // A decided rejection/exhaustion stamped into the queue value:
            // recovery only backfills the dead letter and cleans up.
            Some("rejected" | "exhausted") => {
                self.backfill_decided_outcome(key, &value).await;
                return;
            }
            _ => {}
        }
        match self.kv().get_entity(SERVICE_EVENT_FAILURES, key).await {
            Ok(Some(_)) => {
                self.cleanup_terminal_event(key).await;
                return;
            }
            // The outcome state cannot be confirmed: fail closed. Applying on
            // an unconfirmed duplicate could execute an already-decided op.
            Err(error) => {
                tracing::warn!("[STORE] service event {key} outcome unreadable, skipped: {error}");
                return;
            }
            Ok(None) => {}
        }
        // Legacy queue values written by an older binary carry failure
        // bookkeeping (`last_error_code` + `attempts`) without a decided
        // `outcome`. A deterministic rejection code or a spent retry budget
        // means the event was already decided: promote the decision into the
        // stamped form so the recovery path above owns it, instead of letting
        // the backoff expiry re-execute an op that was already decided.
        if value.get("outcome").is_none() {
            if let Some(last_code) = value.get("last_error_code").cloned() {
                let code: FailureCode =
                    serde_json::from_value(last_code).unwrap_or(FailureCode::Internal);
                let attempts = value.get("attempts").and_then(Value::as_u64).unwrap_or(0);
                if is_deterministic_rejection_code(code) || attempts >= EVENT_MAX_ATTEMPTS {
                    let mut stamped = value.clone();
                    stamp_decided_outcome(
                        &mut stamped,
                        if is_deterministic_rejection_code(code) {
                            "rejected"
                        } else {
                            "exhausted"
                        },
                        code,
                        value
                            .get("last_error_message")
                            .and_then(Value::as_str)
                            .unwrap_or("service event closed without a recorded reason"),
                        attempts,
                        chrono::Utc::now().timestamp_millis(),
                    );
                    match self
                        .kv()
                        .put_entity(SERVICE_EVENTS, key, stamped.clone())
                        .await
                    {
                        // Stamped and durable: recover without ever
                        // re-executing.
                        Ok(()) => self.backfill_decided_outcome(key, &stamped).await,
                        // The stamp write failed; leave the entry untouched —
                        // executing now could replay an already-made decision.
                        // The next scan retries the promotion.
                        Err(error) => tracing::warn!(
                            "[STORE] service event {key} decision promotion failed, will retry: {error}"
                        ),
                    }
                    return;
                }
            }
        }
        // Backoff not due yet: leave the event for a later drain tick.
        if let Some(next_attempt) = value.get("next_attempt_unix_ms").and_then(Value::as_i64) {
            if chrono::Utc::now().timestamp_millis() < next_attempt {
                return;
            }
        }
        if let Err(error) = self.apply_service_event_value(&value).await {
            self.record_event_outcome(key, &value, &error).await;
            return;
        }
        // Stamp the success before removing the queue entry: a crash here
        // leaves a tombstone that the entry check above turns into an
        // idempotent cleanup, never a replay. (The window between the outcome
        // checks and this write is shared by any concurrent consumer; applies
        // are idempotent, so concurrent consumers converge on the same state.)
        let mut tombstone = value.clone();
        if let Some(object) = tombstone.as_object_mut() {
            object.insert("outcome".to_string(), serde_json::json!("applied"));
        }
        if let Err(error) = self.kv().put_entity(SERVICE_EVENTS, key, tombstone).await {
            tracing::warn!(
                "[STORE] service event {key} applied but the tombstone failed: {error}"
            );
            return;
        }
        self.cleanup_terminal_event(key).await;
    }

    /// Remove a decided event from the queue. Failure is harmless: the entry
    /// checks above re-run on later scans and clean up again.
    async fn cleanup_terminal_event(&self, key: &str) {
        if let Err(error) = self.kv().delete_entity(SERVICE_EVENTS, key).await {
            tracing::warn!("[STORE] service event {key} terminal but still queued: {error}");
        }
    }

    /// Close out a failed apply. Deterministic rejections end the event
    /// immediately with the original business reason (dead-letter record
    /// first, then queue removal, so a waiter that sees the event gone can
    /// always read why). Transient failures rewrite the queued event with
    /// bounded-backoff bookkeeping until the budget runs out.
    async fn record_event_outcome(&self, key: &str, value: &Value, error: &Error) {
        let op = value.get("op").and_then(Value::as_str).unwrap_or("");
        let service_name = value
            .get("service_name")
            .and_then(Value::as_str)
            .unwrap_or("");
        let attempts = value.get("attempts").and_then(Value::as_u64).unwrap_or(0) + 1;
        let enqueued = value.get("enqueued_unix_ms").cloned().unwrap_or(Value::Null);
        let now_ms = chrono::Utc::now().timestamp_millis();
        let rejection = is_deterministic_rejection(error);
        if rejection || attempts >= EVENT_MAX_ATTEMPTS {
            let record = serde_json::json!({
                "op": op,
                "service_name": service_name,
                "outcome": if rejection { "rejected" } else { "exhausted" },
                "error_code": error.code(),
                "error_message": error.message(),
                "attempts": attempts,
                "enqueued_unix_ms": enqueued,
                "finished_unix_ms": now_ms,
            });
            match self.kv()
                .put_entity(SERVICE_EVENT_FAILURES, key, record)
                .await
            {
                Ok(()) => {
                    // The record is readable; only now may the event leave
                    // the queue — a waiter that sees the key gone must be
                    // able to read why.
                    match self.kv().delete_entity(SERVICE_EVENTS, key).await {
                        Ok(_) => tracing::warn!(
                            "[STORE] service event {key} closed as {} after {attempts} attempt(s): {}",
                            if rejection { "rejected" } else { "exhausted" },
                            error.message()
                        ),
                        Err(delete_error) => tracing::warn!(
                            "[STORE] service event {key} closed but still queued: {delete_error}"
                        ),
                    }
                    return;
                }
                Err(record_error) => {
                    // The reason must be readable before the event leaves the
                    // queue, but a failed dead-letter write must NOT downgrade
                    // a decided outcome back to replayable backoff
                    // bookkeeping — the backoff expiry would re-execute an op
                    // that was already decided, and re-reading changed state
                    // could flip the original rejection into a legal removal.
                    // Stamp the decision into the queued event instead: from
                    // here scans only backfill the dead letter and clean up,
                    // they never re-execute.
                    tracing::warn!(
                        "[STORE] service event {key} outcome unrecorded, stamping the decision into the queue: {record_error}"
                    );
                    let mut stamped = value.clone();
                    stamp_decided_outcome(
                        &mut stamped,
                        if rejection { "rejected" } else { "exhausted" },
                        error.code(),
                        error.message(),
                        attempts,
                        now_ms,
                    );
                    match self.kv().put_entity(SERVICE_EVENTS, key, stamped).await {
                        Ok(()) => {}
                        Err(stamp_error) => tracing::warn!(
                            "[STORE] service event {key} decision stamp also failed, the next scan re-derives: {stamp_error}"
                        ),
                    }
                    return;
                }
            }
        }
        // Transient within budget: keep the event queued; the pending value
        // itself carries the failure so waiters and inspectors see progress.
        let mut retried = value.clone();
        if let Some(object) = retried.as_object_mut() {
            object.insert("attempts".to_string(), serde_json::json!(attempts));
            object.insert("last_error_code".to_string(), serde_json::json!(error.code()));
            object.insert(
                "last_error_message".to_string(),
                serde_json::json!(error.message()),
            );
            object.insert(
                "next_attempt_unix_ms".to_string(),
                serde_json::json!(now_ms + retry_delay(attempts).as_millis() as i64),
            );
        }
        match self.kv().put_entity(SERVICE_EVENTS, key, retried).await {
            Ok(()) => tracing::warn!(
                "[STORE] service event {key} attempt {attempts}/{EVENT_MAX_ATTEMPTS} failed, retrying: {}",
                error.message()
            ),
            Err(put_error) => tracing::warn!(
                "[STORE] service event {key} attempt {attempts} failed: {}; bookkeeping also failed: {put_error}",
                error.message()
            ),
        }
    }

    /// A queue value whose outcome is already decided (stamped directly, or
    /// promoted from legacy bookkeeping) must only ever reach the dead-letter
    /// store and leave the queue — the op never re-executes. Retries here are
    /// unbounded on purpose: a failing KV write must not flip a decided event
    /// back to replayable; `outcome_write_attempts` only records the effort.
    async fn backfill_decided_outcome(&self, key: &str, value: &Value) {
        let record = serde_json::json!({
            "op": value.get("op").and_then(Value::as_str).unwrap_or(""),
            "service_name": value
                .get("service_name")
                .and_then(Value::as_str)
                .unwrap_or(""),
            "outcome": value.get("outcome").and_then(Value::as_str).unwrap_or(""),
            "error_code": value
                .get("error_code")
                .cloned()
                .unwrap_or(serde_json::json!(FailureCode::Internal)),
            "error_message": value
                .get("error_message")
                .and_then(Value::as_str)
                .unwrap_or("service event closed without a recorded reason"),
            "attempts": value.get("attempts").and_then(Value::as_u64).unwrap_or(0),
            "enqueued_unix_ms": value.get("enqueued_unix_ms").cloned().unwrap_or(Value::Null),
            "finished_unix_ms": value
                .get("finished_unix_ms")
                .and_then(Value::as_i64)
                .unwrap_or_else(|| chrono::Utc::now().timestamp_millis()),
        });
        match self
            .kv()
            .put_entity(SERVICE_EVENT_FAILURES, key, record)
            .await
        {
            Ok(()) => self.cleanup_terminal_event(key).await,
            Err(error) => {
                tracing::warn!(
                    "[STORE] service event {key} decided outcome backfill failed, will retry: {error}"
                );
                let mut stamped = value.clone();
                if let Some(object) = stamped.as_object_mut() {
                    let writes = object
                        .get("outcome_write_attempts")
                        .and_then(Value::as_u64)
                        .unwrap_or(0)
                        + 1;
                    object.insert(
                        "outcome_write_attempts".to_string(),
                        serde_json::json!(writes),
                    );
                }
                if let Err(put_error) = self.kv().put_entity(SERVICE_EVENTS, key, stamped).await {
                    tracing::warn!(
                        "[STORE] service event {key} backfill bookkeeping also failed: {put_error}"
                    );
                }
            }
        }
    }

    async fn apply_service_event_value(&self, value: &Value) -> Result<()> {
        let op = value.get("op").and_then(Value::as_str).unwrap_or("");
        match op {
            "add" | "update" => {
                let service_name = event_name(value)?;
                let config: ServerConfig = event_field(value, "config")?;
                self.register_configured_definition(service_name, &config)
                    .await?;
                self.connect_desired_running_instances(Some(service_name))
                    .await;
                self.sync_mcp_json(service_name, Some(&config))?;
            }
            "remove" => {
                let service_name = event_name(value)?;
                self.kernel
                    .control
                    .finish_remove_service(self, service_name)
                    .await?;
                self.sync_mcp_json(service_name, None)?;
            }
            "declare_scope" => {
                self.kernel
                    .control
                    .apply_declare_service_scope(
                        self,
                        event_name(value)?,
                        &event_field(value, "scope")?,
                        event_field(value, "descriptor")?,
                    )
                    .await?;
            }
            "remove_scope" => {
                self.kernel
                    .control
                    .apply_remove_service_scope(
                        self,
                        event_name(value)?,
                        &event_field(value, "scope")?,
                    )
                    .await?;
            }
            "reset_scope" => {
                self.kernel
                    .control
                    .apply_reset_scope(self, &event_field(value, "scope")?)
                    .await?;
            }
            "reset_config" => {
                self.kernel.control.apply_reset_config(self).await?;
            }
            other => {
                return Err(Error::new(
                    FailureCode::InvalidInput,
                    format!("unknown service event op: {other}"),
                ));
            }
        }
        Ok(())
    }

    fn sync_mcp_json(&self, service_name: &str, config: Option<&ServerConfig>) -> Result<()> {
        if !self.kernel.runtime.sync_config_file {
            return Ok(());
        }
        let mut stored = self.kernel.control.config_manager.load_or_empty()?;
        match config {
            Some(config) => {
                stored
                    .mcp_servers
                    .insert(service_name.to_string(), config.clone());
            }
            None => {
                stored.mcp_servers.remove(service_name);
            }
        }
        self.kernel.control.config_manager.save(&stored)?;
        Ok(())
    }
}

fn event_name(value: &Value) -> Result<&str> {
    value
        .get("service_name")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            Error::new(
                FailureCode::InvalidInput,
                "service event missing service_name".to_string(),
            )
        })
}

fn event_field<T: DeserializeOwned>(value: &Value, field: &str) -> Result<T> {
    let raw = value.get(field).cloned().ok_or_else(|| {
        Error::new(
            FailureCode::InvalidInput,
            format!("service event missing {field}"),
        )
    })?;
    serde_json::from_value(raw)
        .map_err(|error| Error::new(FailureCode::InvalidInput, error.to_string()))
}

/// Rebuild the initiator-facing error from a dead-letter record: the original
/// business code and message for rejections, the budget story for exhaustion.
fn event_outcome_error(record: &Value) -> Error {
    let code = record
        .get("error_code")
        .cloned()
        .and_then(|value| serde_json::from_value::<FailureCode>(value).ok())
        .unwrap_or(FailureCode::Internal);
    let message = record
        .get("error_message")
        .and_then(Value::as_str)
        .unwrap_or("service event closed without a recorded reason");
    if record.get("outcome").and_then(Value::as_str) == Some("exhausted") {
        Error::new(
            code,
            format!("service event apply exhausted its retry budget: {message}"),
        )
    } else {
        Error::new(code, message.to_string())
    }
}
