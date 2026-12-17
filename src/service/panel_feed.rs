use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use openkeyv::{AsyncChangeFeed, ChangeFeedRequest, ChangeFilter, ChangeOperation, ChangeStart, Revision};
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

/// How long an execution claim on a queued event is honored before another
/// consumer may take it over. Only covers the in-memory execution window
/// (bounded by the business ops' own timeouts); a claim abandoned by a dead
/// or stuck holder is recovered after the lease through the premise check.
const CLAIM_LEASE_MS: i64 = 5_000;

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
                        // A decided rejection/exhaustion (or a stale close)
                        // answers the initiator with the original business
                        // reason right away — the queue value itself carries
                        // the decision, even while the dead-letter backfill
                        // is still pending.
                        if matches!(
                            value.get("outcome").and_then(Value::as_str),
                            Some("rejected" | "exhausted" | "stale")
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
        // The value is read together with its store revision: every write
        // below that must stay exclusive (claim, decision stamp, tombstone)
        // is a CAS on that revision, so a consumer holding a stale snapshot
        // loses the CAS and re-reads instead of acting on outdated state.
        let (value, revision) = match self
            .kv()
            .get_entity_with_revision(SERVICE_EVENTS, key)
            .await
        {
            Ok(Some(pair)) => pair,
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
            // A decided rejection/exhaustion/stale-close stamped into the
            // queue value: recovery only backfills the dead letter and
            // cleans up.
            Some("rejected" | "exhausted" | "stale") => {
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
                        .compare_and_put_entity_revision(SERVICE_EVENTS, key, &revision, stamped.clone())
                        .await
                    {
                        // Stamped and durable: recover without ever
                        // re-executing.
                        Ok(Some(_)) => {
                            self.backfill_decided_outcome(key, &stamped).await;
                        }
                        // Lost the promotion to a concurrent consumer, or the
                        // stamp write failed; either way the entry stays
                        // untouched — executing now could replay an
                        // already-made decision. The next scan re-reads.
                        outcome => {
                            if let Err(error) = outcome {
                                tracing::warn!(
                                    "[STORE] service event {key} decision promotion failed, will retry: {error}"
                                );
                            }
                        }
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
        // A claim past its lease is either a live slow execution or an
        // abandoned one. Only the premise decides which: if the bindings are
        // untouched since the claim, the op never completed and taking the
        // execution right over is safe; if they changed, the undecided
        // request is stale and must not act on the newer bindings.
        if let Some(claimed_at) = value.get("claim_unix_ms").and_then(Value::as_i64) {
            if chrono::Utc::now().timestamp_millis() < claimed_at + CLAIM_LEASE_MS {
                // Inside the lease the holder is presumed live and exclusive.
                return;
            }
            let premise = match self.binding_premise().await {
                Ok(premise) => premise,
                Err(error) => {
                    tracing::warn!(
                        "[STORE] service event {key} claim premise unreadable, skipped: {error}"
                    );
                    return;
                }
            };
            if value.get("claim_premise") != Some(&premise) {
                self.close_stale_event(key, &value, &revision).await;
                return;
            }
        }
        // Win the execution right with a revision CAS (first claim, or a
        // takeover of an expired claim whose premise still holds). A stale
        // snapshot — read before another consumer's claim or decision —
        // loses here, is discarded, and the next scan re-reads the newer
        // value (which carries the winner's decision).
        let Some((claimed, revision)) = self.claim_service_event(key, &value, &revision).await
        else {
            return;
        };
        self.execute_claimed_event(key, claimed, revision).await;
    }

    /// Stamp an undecided, lease-expired claim as `stale` when the bindings
    /// changed since it was taken: the holder's outcome is unknown (it may
    /// have executed, rejected, or died), so the only safe close is "did not
    /// act". This is what protects a caller's re-established binding when a
    /// rejection could not be persisted before an interruption.
    async fn close_stale_event(&self, key: &str, value: &Value, revision: &Revision) {
        let mut closed = value.clone();
        stamp_decided_outcome(
            &mut closed,
            "stale",
            FailureCode::ConfigConflict,
            "service state changed while the event was undecided; the request was not applied",
            value.get("attempts").and_then(Value::as_u64).unwrap_or(0),
            chrono::Utc::now().timestamp_millis(),
        );
        match self
            .kv()
            .compare_and_put_entity_revision(SERVICE_EVENTS, key, revision, closed.clone())
            .await
        {
            // The close is fenced by the claim's revision: a holder that lost
            // its claim cannot overwrite this decision with a tombstone.
            Ok(Some(_)) => self.backfill_decided_outcome(key, &closed).await,
            Ok(None) => {} // taken over meanwhile; the new holder decides
            Err(error) => {
                tracing::warn!(
                    "[STORE] service event {key} stale close failed, will retry: {error}"
                );
            }
        }
    }

    /// Win the exclusive execution right for one scan of `key`: a CAS that
    /// lands only if nothing wrote the key since it was read. The claim is
    /// persisted processing state — a crash after it leaves a recoverable
    /// marker whose premise tells recovery whether the op can act.
    async fn claim_service_event(
        &self,
        key: &str,
        value: &Value,
        revision: &Revision,
    ) -> Option<(Value, Revision)> {
        let premise = match self.binding_premise().await {
            Ok(premise) => premise,
            Err(error) => {
                tracing::warn!("[STORE] service event {key} premise unreadable, skipped: {error}");
                return None;
            }
        };
        let mut claimed = value.clone();
        if let Some(object) = claimed.as_object_mut() {
            object.insert(
                "claim_unix_ms".to_string(),
                serde_json::json!(chrono::Utc::now().timestamp_millis()),
            );
            object.insert("claim_premise".to_string(), premise);
        }
        match self
            .kv()
            .compare_and_put_entity_revision(SERVICE_EVENTS, key, revision, claimed.clone())
            .await
        {
            Ok(Some(revision)) => Some((claimed, revision)),
            // Another consumer claimed, decided or removed the event between
            // our read and our claim: discard this snapshot.
            Ok(None) => None,
            Err(error) => {
                tracing::warn!("[STORE] service event {key} claim failed: {error}");
                None
            }
        }
    }

    /// Fingerprint of every service's binding state: definition revision plus
    /// the revision of each declared scope. A claim stores it; recovery
    /// compares it against the current state to tell "the op never completed"
    /// (unchanged — safe to re-execute) from "the world moved on" (changed —
    /// the undecided request must not act on the newer bindings).
    /// ponytail: an identical re-declaration keeps the descriptor revision,
    /// so it is indistinguishable from "never re-declared"; closing that
    /// corner needs a per-binding write generation.
    async fn binding_premise(&self) -> Result<Value> {
        let config = self.show_config_entry().await?;
        let mut entries: Vec<Value> = config
            .mcp_servers
            .iter()
            .map(|(name, server)| {
                let scopes = server.scopes();
                let mut declared: Vec<(String, u64)> = scopes
                    .agents
                    .iter()
                    .map(|(agent_id, descriptor)| {
                        (format!("agent:{agent_id}"), descriptor.revision.max(1))
                    })
                    .collect();
                if let Some(store) = scopes.store.as_ref() {
                    declared.push(("store".to_string(), store.revision.max(1)));
                }
                declared.sort();
                serde_json::json!({
                    "service": name,
                    "definition": server.definition_revision(),
                    "scopes": declared,
                })
            })
            .collect();
        entries.sort_by_key(|entry| entry["service"].as_str().unwrap_or("").to_string());
        Ok(Value::Array(entries))
    }

    /// Run the business op as the claim holder. Every commit is fenced by the
    /// claim's revision: if the claim was taken over meanwhile, the holder's
    /// writes lose their CAS and the new holder's premise check owns the
    /// outcome — a lost holder can never overwrite a decision it cannot see.
    async fn execute_claimed_event(&self, key: &str, value: Value, revision: Revision) {
        match self.apply_service_event_value(&value).await {
            Ok(()) => {
                // Stamp the success before removing the queue entry: a crash
                // here leaves a tombstone that the entry check above turns
                // into an idempotent cleanup, never a replay.
                let mut tombstone = value.clone();
                if let Some(object) = tombstone.as_object_mut() {
                    object.insert("outcome".to_string(), serde_json::json!("applied"));
                }
                match self
                    .kv()
                    .compare_and_put_entity_revision(SERVICE_EVENTS, key, &revision, tombstone)
                    .await
                {
                    Ok(Some(_)) => self.cleanup_terminal_event(key).await,
                    // The claim was taken over while we executed. Our op ran,
                    // but the takeover's premise now sees changed state and
                    // closes the event stale — conservative, and it never
                    // replays our op against the newer bindings.
                    Ok(None) => tracing::warn!(
                        "[STORE] service event {key} executed but its claim was taken over; the new holder owns the outcome"
                    ),
                    Err(error) => tracing::warn!(
                        "[STORE] service event {key} applied but the tombstone failed: {error}"
                    ),
                }
            }
            Err(error) => self.record_event_outcome(key, &value, &revision, &error).await,
        }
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
    /// bounded-backoff bookkeeping until the budget runs out. Every write is
    /// fenced by the claim's revision: a holder that was taken over meanwhile
    /// cannot clobber the new holder's state.
    async fn record_event_outcome(
        &self,
        key: &str,
        value: &Value,
        revision: &Revision,
        error: &Error,
    ) {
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
                    // Stamp the decision into the queued event instead, fenced
                    // by the claim revision: from here scans only backfill the
                    // dead letter and clean up, they never re-execute. If even
                    // the stamp fails, the claimed value with its premise
                    // remains the durable processing state and recovery owns
                    // the outcome (re-execute on unchanged premise, stale
                    // close otherwise — a rejection decided only in memory is
                    // re-derived safely because the premise is untouched).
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
                    match self
                        .kv()
                        .compare_and_put_entity_revision(SERVICE_EVENTS, key, revision, stamped)
                        .await
                    {
                        Ok(Some(_)) => {}
                        // The claim was taken over meanwhile: the new holder's
                        // premise check decides; our in-memory decision is
                        // dropped, never written over theirs.
                        Ok(None) => tracing::warn!(
                            "[STORE] service event {key} lost its claim before the decision stamp"
                        ),
                        Err(stamp_error) => tracing::warn!(
                            "[STORE] service event {key} decision stamp also failed, the claim premise drives recovery: {stamp_error}"
                        ),
                    }
                    return;
                }
            }
        }
        // Transient within budget: keep the event queued; the pending value
        // itself carries the failure so waiters and inspectors see progress.
        // The claim is dropped — the retry re-claims with a fresh premise
        // against whatever state is current then.
        let mut retried = value.clone();
        if let Some(object) = retried.as_object_mut() {
            object.remove("claim_unix_ms");
            object.remove("claim_premise");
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
        match self
            .kv()
            .compare_and_put_entity_revision(SERVICE_EVENTS, key, revision, retried)
            .await
        {
            Ok(Some(_)) => tracing::warn!(
                "[STORE] service event {key} attempt {attempts}/{EVENT_MAX_ATTEMPTS} failed, retrying: {}",
                error.message()
            ),
            Ok(None) => tracing::warn!(
                "[STORE] service event {key} attempt {attempts} failed: {}; its claim was taken over, the new holder decides",
                error.message()
            ),
            Err(put_error) => tracing::warn!(
                "[STORE] service event {key} attempt {attempts} failed: {}; bookkeeping also failed: {put_error}",
                error.message()
            ),
        }
    }

    /// A queue value whose outcome is already decided (stamped directly,
    /// promoted from legacy bookkeeping, or closed stale) must only ever
    /// reach the dead-letter store and leave the queue — the op never
    /// re-executes. Retries here are unbounded on purpose: a failing KV write
    /// must not flip a decided event back to replayable;
    /// `outcome_write_attempts` only records the effort. Their PACE is
    /// bounded per key (`next_backfill_unix_ms`): without it a fast-failing
    /// dead-letter write pairs with its own bookkeeping notification into a
    /// tight apply loop that starves every other due event of scan time
    /// (95k writes in 3.2s was measured).
    async fn backfill_decided_outcome(&self, key: &str, value: &Value) {
        if let Some(next) = value.get("next_backfill_unix_ms").and_then(Value::as_i64) {
            if chrono::Utc::now().timestamp_millis() < next {
                return;
            }
        }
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
                let writes = stamped
                    .get("outcome_write_attempts")
                    .and_then(Value::as_u64)
                    .unwrap_or(0)
                    + 1;
                if let Some(object) = stamped.as_object_mut() {
                    object.insert(
                        "outcome_write_attempts".to_string(),
                        serde_json::json!(writes),
                    );
                    object.insert(
                        "next_backfill_unix_ms".to_string(),
                        serde_json::json!(
                            chrono::Utc::now().timestamp_millis()
                                + retry_delay(writes).as_millis() as i64
                        ),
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
