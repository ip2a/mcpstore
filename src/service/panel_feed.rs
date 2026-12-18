use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use openkeyv::{AsyncChangeFeed, ChangeFeedRequest, ChangeFilter, ChangeOperation, ChangeStart, Revision};
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::config::ScopeDescriptor;
use crate::kv::KvLayerManager;
use crate::store::prelude::*;
use crate::store::PanelRole;

pub(crate) const SERVICE_SYNC_DEBTS: &str = "service_sync_debts";
pub(crate) const SERVICE_EVENTS: &str = "service_events";
/// Durable takeover records for committed-sync debts whose queue stamp
/// lost its CAS: the queue entity was rewritten or closed by another
/// holder, so the stamp can only live in memory on the losing attempt.
/// The seed reads these alongside the queue stamps and consumes them
/// once the file flush removed (or outgrew) their echoes.
const SERVICE_EVENT_FAILURES: &str = "service_event_failures";
/// Transient apply failures retry at most this many times (backoff
/// 1/2/4/8s); then the event moves to `service_event_failures` carrying its
/// last error. Deterministic rejections never retry at all.
const EVENT_MAX_ATTEMPTS: u64 = 5;
/// Bounded re-submit budget for a decision stamp that keeps failing as a
/// store error (see the retry loop in record_event_outcome).
const DECISION_STAMP_RETRY_DELAY_MS: u64 = 100;

/// Event keys whose decided outcome is being re-submitted by a detached
/// task because the in-feed stamp write kept failing transiently. The
/// scan leaves these events alone: the re-submission owns the event
/// until its stamp lands or the takeover is confirmed — taking the
/// execution right meanwhile would re-run the business op behind a
/// decision that is still trying to reach durability. In-memory on
/// purpose: if the process dies, the claim-lease premise recovery is
/// exactly the crash path this registry must not shadow.
static DECISION_RESUBMITS: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashSet<String>>,
> = std::sync::OnceLock::new();

fn decision_resubmits(
) -> std::sync::MutexGuard<'static, std::collections::HashSet<String>> {
    DECISION_RESUBMITS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn decision_resubmit_in_flight(key: &str) -> bool {
    decision_resubmits().contains(key)
}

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
            // An independent 1s rescan: a per-iteration sleep would restart
            // its full second on every notification, so a steady legal
            // notification stream (config churn) starves the backoff/expiry
            // scans indefinitely.
            let mut rescan = tokio::time::interval_at(
                tokio::time::Instant::now() + Duration::from_secs(1),
                Duration::from_secs(1),
            );
            // Delay, not Skip: a tick whose deadline passed while the loop
            // was busy applying a notification must still fire (once) at the
            // next poll — Skip drops it outright whenever the poll lands
            // even slightly late, which under a steady notification stream
            // means never.
            rescan.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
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
                    _ = rescan.tick() => {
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
        // A decided outcome being re-submitted by a detached task owns the
        // event until it lands or the takeover is confirmed; claiming it
        // here would re-run the business op behind that decision.
        if decision_resubmit_in_flight(key) {
            return;
        }
        // A claim past its lease is either a live slow execution or an
        // abandoned one. Only the premise decides which: if the bindings this
        // op touches are untouched since the claim, the op never completed
        // and taking the execution right over is safe; if they changed, the
        // undecided request is stale and must not act on the newer bindings.
        let op = value.get("op").and_then(Value::as_str).unwrap_or("");
        if let Some(claimed_at) = value.get("claim_unix_ms").and_then(Value::as_i64) {
            if chrono::Utc::now().timestamp_millis() < claimed_at + CLAIM_LEASE_MS {
                // Inside the lease the holder is presumed live and exclusive.
                return;
            }
        }
        // The premise covers only what this op actually reads and writes
        // (see PremiseScope). Read it once, before claiming, and book an
        // unreadable one against the event's retry budget like any other
        // transient failure — an unbounded skip here let a broken premise
        // read starve an event forever without ever consuming its budget.
        let filter = match premise_filter(op, &value) {
            Ok(filter) => filter,
            Err(error) => {
                // Unknown op: the same deterministic rejection the executor
                // would produce, closed here so it never occupies a claim.
                self.record_event_outcome(key, &value, &revision, &error)
                    .await;
                return;
            }
        };
        let premise = match self.binding_premise(filter).await {
            Ok(premise) => premise,
            Err(error) => {
                self.record_event_outcome(key, &value, &revision, &error)
                    .await;
                return;
            }
        };
        if let Some(claimed_at) = value.get("claim_unix_ms").and_then(Value::as_i64) {
            if chrono::Utc::now().timestamp_millis() >= claimed_at + CLAIM_LEASE_MS
                && value.get("claim_premise") != Some(&premise)
                // A committed-pending stamp means the op DID complete its
                // commit — the premise mismatch is its own doing. The event
                // must resume the owed sync (the generation fence re-proves
                // ownership), never close as stale with the sync still owed.
                && value.get("committed_sync").is_none()
            {
                self.close_stale_event(key, &value, &revision).await;
                return;
            }
        }
        // Win the execution right with a revision CAS (first claim, or a
        // takeover of an expired claim whose premise still holds). A stale
        // snapshot — read before another consumer's claim or decision —
        // loses here, is discarded, and the next scan re-reads the newer
        // value (which carries the winner's decision).
        let Some((claimed, revision)) =
            self.claim_service_event(key, &value, &revision, premise).await
        else {
            return;
        };
        self.execute_claimed_event(key, claimed, revision).await;
    }

    /// Stamp an undecided, lease-expired claim as `stale` when the bindings
    /// it locked changed since it was taken: the holder's outcome is unknown
    /// (it may have executed, rejected, or died), so there is no evidence to
    /// claim either way. The close says exactly that — it never infers
    /// "not applied" — and refuses to act on the newer bindings.
    async fn close_stale_event(&self, key: &str, value: &Value, revision: &Revision) {
        let mut closed = value.clone();
        stamp_decided_outcome(
            &mut closed,
            "stale",
            FailureCode::ConfigConflict,
            "service state changed while the event was undecided; its outcome could not be confirmed",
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
            Ok(Some(_)) => {
                // An unstamped remove_scope closed on a changed premise may be
                // closing a COMMITTED removal: the definition commit landed
                // under the parked or dead holder, its committed-sync stamp
                // never did. Derive the debt from the durable world now — the
                // very next reseed must see it, not whenever (or whether) the
                // original holder regains scheduling.
                if value.get("op").and_then(Value::as_str) == Some("remove_scope")
                    && value.get("committed_sync").is_none()
                {
                    if let (Ok(service_name), Ok(scope)) = (
                        event_name(value),
                        serde_json::from_value::<crate::identity::ScopeRef>(
                            value.get("scope").cloned().unwrap_or(Value::Null),
                        ),
                    ) {
                        self.record_committed_removal_debt(
                            &service_name,
                            &scope,
                            value.get("scope").cloned().unwrap_or(Value::Null),
                            value.get("claim_premise"),
                        )
                        .await;
                    }
                }
                self.backfill_decided_outcome(key, &closed).await
            }
            Ok(None) => {} // taken over meanwhile; the new holder decides
            Err(error) => {
                tracing::warn!(
                    "[STORE] service event {key} stale close failed, will retry: {error}"
                );
            }
        }
    }

    /// Durable witness for a committed-but-unsynced scope removal, derived by
    /// a closer that cannot know the original holder's in-memory stamp. The
    /// deleted generation comes from the closed claim's own premise — the
    /// generation the claim locked and the commit (when it landed) verified
    /// and deleted — so it cannot drift with a successor that re-declares in
    /// any process while the derivation is in flight. Over-debt is harmless:
    /// the seed strips only generations at or below the debt and consumes
    /// debts it cannot act on. Insert-only CAS: an existing record for the
    /// same debt stands.
    pub(crate) async fn record_committed_removal_debt(
        &self,
        service_name: &str,
        scope: &crate::identity::ScopeRef,
        scope_json: Value,
        claim_premise: Option<&Value>,
    ) {
        // Modern claims freeze their binding generation in the premise, so
        // the debt names exactly what the commit deleted and is immune to
        // any successor timing. Legacy-format claims carry no premise (and a
        // premise that names no generation witnesses nothing either), so the
        // generation is derived under the successor guard below.
        let deleted_generation = match claim_premise
            .and_then(|premise| premise_generation(premise, service_name, scope))
        {
            Some(generation) => generation,
            None => {
                let Some(generation) = self
                    .legacy_removal_debt_generation(service_name, scope)
                    .await
                else {
                    tracing::warn!(
                        "[STORE] sync debt for {service_name} {scope:?} skipped, no witness names the deleted generation"
                    );
                    return;
                };
                generation
            }
        };
        // No liveness skip on the premise path: a premise change implies the
        // binding's scope entry moved (base changes bump every generation),
        // so a descriptor still at the claimed generation can only be a
        // transient cross-process view lag — and skipping the debt there
        // could miss a real one. Over-debt is harmless: the seed strips only
        // generations <= the debt and consumes debts it cannot act on.
        #[cfg(test)]
        if self.namespace().starts_with("rr4-r6-casloss-trace-") {
            use std::sync::atomic::Ordering::SeqCst;
            crate::kv::entity::event_faults::DERIVATION_PARKED.store(1, SeqCst);
            crate::kv::entity::event_faults::park_after_definition_commit().await;
            crate::kv::entity::event_faults::DERIVATION_PARKED.store(0, SeqCst);
        }
        let scope_tag = match scope {
            crate::identity::ScopeRef::Store => "store".to_string(),
            crate::identity::ScopeRef::Agent { agent_id } => format!("agent:{agent_id}"),
        };
        let debt_key = format!("{service_name}:{scope_tag}:{deleted_generation}:sync-debt");
        let debt = serde_json::json!({
            "committed_sync": {
                "service_name": service_name,
                "scope": scope_json,
                "deleted_generation": deleted_generation,
                "at_unix_ms": chrono::Utc::now().timestamp_millis(),
            },
        });
        if let Err(error) = self
            .kv()
            .compare_and_put_entity(SERVICE_SYNC_DEBTS, &debt_key, None, debt)
            .await
        {
            tracing::warn!(
                "[STORE] service sync debt {debt_key} could not be recorded: {error}"
            );
        }
    }

    /// Legacy-format claims predate the premise fingerprint, so the deleted
    /// generation is derived here under a successor guard: the counter read
    /// is only trusted while the definition shows no descriptor both before
    /// and after it. No descriptor means no successor has re-declared, so
    /// the counter's last allocation is exactly the generation the commit
    /// deleted, and a successor standing up later takes a fresh generation
    /// above it and survives the seed. If a successor DOES appear, its
    /// declare overwrote the removed binding's file echo — or the seed heals
    /// the file from the KV identity — so nothing is owed and skipping is
    /// safe. This guard is what keeps a cross-process successor from being
    /// stripped by a debt that names its generation.
    async fn legacy_removal_debt_generation(
        &self,
        service_name: &str,
        scope: &crate::identity::ScopeRef,
    ) -> Option<u64> {
        let descriptor_present = |definition: &Option<crate::registry::ServiceDefinition>| {
            definition
                .as_ref()
                .and_then(|definition| definition.scopes.descriptor(scope))
                .is_some()
        };
        let before = self.definition_from_kv(service_name).await.ok()?;
        if descriptor_present(&before) {
            return None;
        }
        #[cfg(test)]
        if self.namespace().starts_with("rr4-r6-legacy-") {
            use std::sync::atomic::Ordering::SeqCst;
            crate::kv::entity::event_faults::LEGACY_DERIVATION_PARKED.store(1, SeqCst);
            crate::kv::entity::event_faults::park_legacy_derivation().await;
            crate::kv::entity::event_faults::LEGACY_DERIVATION_PARKED.store(0, SeqCst);
        }
        let scope_tag = match scope {
            crate::identity::ScopeRef::Store => "store".to_string(),
            crate::identity::ScopeRef::Agent { agent_id } => format!("agent:{agent_id}"),
        };
        let counter_key = format!("{service_name}:{scope_tag}");
        let generation = self
            .kv()
            .get_entity(crate::kv::collections::BINDING_GENERATIONS, &counter_key)
            .await
            .ok()?
            .and_then(|value| value.get("generation").and_then(Value::as_u64))?;
        let after = self.definition_from_kv(service_name).await.ok()?;
        if descriptor_present(&after) {
            return None;
        }
        Some(generation)
    }

    /// Win the exclusive execution right for one scan of `key`: a CAS that
    /// lands only if nothing wrote the key since it was read. The claim is
    /// persisted processing state — a crash after it leaves a recoverable
    /// marker whose premise tells recovery whether the op can act.
    /// `premise` was already read (and budgeted) by the caller: a claim never
    /// re-reads it.
    async fn claim_service_event(
        &self,
        key: &str,
        value: &Value,
        revision: &Revision,
        premise: Value,
    ) -> Option<(Value, Revision)> {
        let mut claimed = value.clone();
        if let Some(object) = claimed.as_object_mut() {
            object.insert(
                "claim_unix_ms".to_string(),
                serde_json::json!(chrono::Utc::now().timestamp_millis()),
            );
            // Recovery keeps the ORIGINAL request's premise: an interrupted
            // claim re-claims against the bindings its request first locked.
            // Re-reading here would silently adopt whatever a rebind put in
            // place during the interruption — exactly the newer state the
            // stale check exists to refuse.
            object
                .entry("claim_premise".to_string())
                .or_insert(premise);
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

    /// Persist the committed-pending stamp of a remove_scope whose definition
    /// commit just landed, claim-fenced: `service_name` + the event's own raw
    /// scope value + the deleted generation. The stamp routes every later
    /// scan to the re-entrant sync ([`Self::committed_sync_of`]) and holds
    /// the stale-close off — the debt is finished, never re-decided. On CAS
    /// loss or failure the sync still proceeds this attempt (best effort);
    /// recovery then owns the outcome exactly as before this stamp existed.
    async fn stamp_committed_sync(
        &self,
        key: &str,
        revision: &mut Revision,
        value: &mut Value,
        service_name: &str,
        deleted_generation: u64,
    ) {
        let mut stamped = value.clone();
        if let Some(object) = stamped.as_object_mut() {
            object.insert(
                "committed_sync".to_string(),
                serde_json::json!({
                    "service_name": service_name,
                    "scope": value.get("scope").cloned().unwrap_or(Value::Null),
                    "deleted_generation": deleted_generation,
                    "at_unix_ms": chrono::Utc::now().timestamp_millis(),
                }),
            );
        }
        match self
            .kv()
            .compare_and_put_entity_revision(SERVICE_EVENTS, key, revision, stamped.clone())
            .await
        {
            Ok(Some(new_revision)) => {
                *revision = new_revision;
                *value = stamped;
            }
            Ok(None) => {
                tracing::warn!(
                    "[STORE] service event {key} lost its claim before the committed-sync stamp; the sync proceeds best-effort"
                );
                // The queue write lost, but this attempt still owes the sync.
                // If the sync below fails transiently, the backoff write
                // serializes THIS in-memory value: without the stamp the next
                // claim would re-run the business half, deterministically
                // reject "not declared", and dead-letter with the file sync
                // still owed. Keep the stamp (revision untouched — the write
                // did not land) so the debt travels with the event.
                let debt_stamp = stamped.get("committed_sync").cloned();
                *value = stamped;
                // The in-memory stamp dies with this holder: record the debt
                // durably so a restart still strips the file echo after the
                // queue entity was rewritten or closed by another holder.
                // Insert-only: an existing record for the same debt is
                // already enough.
                let debt_key = format!("{key}:sync-debt");
                if let Err(error) = self
                    .kv()
                    .compare_and_put_entity(
                        SERVICE_SYNC_DEBTS,
                        &debt_key,
                        None,
                        serde_json::json!({
                            "committed_sync": debt_stamp.unwrap_or(Value::Null),
                        }),
                    )
                    .await
                {
                    tracing::warn!(
                        "[STORE] service event {key} could not record its committed-sync debt durably: {error}"
                    );
                }
            }
            Err(error) => {
                tracing::warn!(
                    "[STORE] service event {key} committed-sync stamp failed: {error}; the sync proceeds best-effort"
                );
                // Same debt-retention as the CAS-loss arm above.
                *value = stamped;
            }
        }
    }

    /// Fingerprint of the bindings an op actually reads and writes: the
    /// definition revision plus, per declared scope, its descriptor revision
    /// and write generation. A claim stores it; recovery compares it against
    /// the current state to tell "the op never completed" (unchanged — safe
    /// to re-execute) from "the world moved on" (changed — the undecided
    /// request must not act on the newer bindings). Generation, not
    /// revision, is the load-bearing field: a revision restarts at 1 when a
    /// binding is deleted and re-declared, a generation never does.
    pub(crate) async fn binding_premise(&self, filter: PremiseScope) -> Result<Value> {
        let config = self.show_config_entry().await?;
        let mut entries: Vec<Value> = config
            .mcp_servers
            .iter()
            .filter(|(name, _)| match &filter {
                PremiseScope::Config | PremiseScope::ConfigScope(_) => true,
                PremiseScope::Service(wanted) => *name == wanted,
                PremiseScope::Binding { service, .. } => *name == service,
            })
            .map(|(name, server)| {
                let scopes = server.scopes();
                let mut declared: Vec<(String, Value)> = scopes
                    .agents
                    .iter()
                    .map(|(agent_id, descriptor)| {
                        let scope = ScopeRef::Agent {
                            agent_id: agent_id.clone(),
                        };
                        (scope_tag(&scope), scope_entry(&scope, descriptor))
                    })
                    .collect();
                if let Some(store) = scopes.store.as_ref() {
                    declared.push(("store".to_string(), scope_entry(&ScopeRef::Store, store)));
                }
                declared.sort_by(|a, b| a.0.cmp(&b.0));
                // Scope ops lock just the binding they target; a descriptor
                // bump on a sibling scope must not invalidate their claim.
                if let PremiseScope::Binding { scope, .. } = &filter {
                    let tag = scope_tag(scope);
                    declared.retain(|(tag_entry, _)| tag_entry == &tag);
                }
                if let PremiseScope::ConfigScope(scope) = &filter {
                    let tag = scope_tag(scope);
                    declared.retain(|(tag_entry, _)| tag_entry == &tag);
                }
                serde_json::json!({
                    "service": name,
                    "definition": server.definition_revision(),
                    "scopes": declared.into_iter().map(|(_, entry)| entry).collect::<Vec<_>>(),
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
        // Mutable through the op: a remove_scope stamps its committed-pending
        // state mid-op, and the updated value+revision must flow into the
        // tombstone and the failure bookkeeping below.
        let mut value = value;
        let mut revision = revision;
        match self
            .apply_service_event_value(key, &mut revision, &mut value)
            .await
        {
            Ok(()) => {
                // Stamp the success before removing the queue entry: a crash
                // here leaves a tombstone that the entry check above turns
                // into an idempotent cleanup, never a replay.
                let mut tombstone = value.clone();
                if let Some(object) = tombstone.as_object_mut() {
                    object.insert("outcome".to_string(), serde_json::json!("applied"));
                }
                let mut tombstone_error = None;
                for _ in 0..2 {
                    match self
                        .kv()
                        .compare_and_put_entity_revision(
                            SERVICE_EVENTS,
                            key,
                            &revision,
                            tombstone.clone(),
                        )
                        .await
                    {
                        Ok(Some(_)) => {
                            self.cleanup_terminal_event(key).await;
                            return;
                        }
                        // The claim was taken over while we executed. Our op
                        // ran, but the takeover's premise now sees changed
                        // state and closes the event stale — conservative, and
                        // it never replays our op against the newer bindings.
                        Ok(None) => {
                            tracing::warn!(
                                "[STORE] service event {key} executed but its claim was taken over; the new holder owns the outcome"
                            );
                            return;
                        }
                        Err(error) => tombstone_error = Some(error),
                    }
                }
                let error = tombstone_error.expect("the loop runs at least once");
                // The op already EXECUTED; a persistently failing tombstone
                // must not leave the claim in a state recovery would read as
                // "never ran" (the premise still matches only if the op had no
                // effect — for a completed unbind it cannot). Stamp the
                // executed decision into the queue, claim-fenced: scans then
                // only backfill and clean up, they never re-execute.
                let mut stamped = tombstone.clone();
                stamp_decided_outcome(
                    &mut stamped,
                    "applied",
                    FailureCode::Internal,
                    "the op completed; its confirmation was not writable at first and is retried by recovery",
                    value
                        .get("attempts")
                        .and_then(Value::as_u64)
                        .unwrap_or(0),
                    chrono::Utc::now().timestamp_millis(),
                );
                match self
                    .kv()
                    .compare_and_put_entity_revision(SERVICE_EVENTS, key, &revision, stamped)
                    .await
                {
                    Ok(Some(_)) => self.cleanup_terminal_event(key).await,
                    Ok(None) => tracing::warn!(
                        "[STORE] service event {key} executed but its claim was taken over; the new holder owns the outcome"
                    ),
                    // Even the stamp failed: the claim stays durable. If the
                    // op changed any binding it locked, the expired lease hits
                    // the premise mismatch and closes the event stale — an
                    // executed op is never re-run.
                    Err(stamp_error) => tracing::warn!(
                        "[STORE] service event {key} applied but its outcome stayed unwritable (tombstone: {error}; stamp: {stamp_error}); the claim premise drives recovery"
                    ),
                }
            }
            Err(error) => {
                self.record_event_outcome(key, &value, &revision, &error)
                    .await;
                #[cfg(test)]
                if self.namespace().starts_with("rr4-r6-delta-") {
                    use crate::kv::entity::event_faults as faults;
                    use std::sync::atomic::Ordering::SeqCst;
                    if self.kv() as *const _ as usize != faults::B.load(SeqCst) {
                        faults::OLD_DONE.store(true, SeqCst);
                    }
                }
            }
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
            #[cfg(test)]
            {
                use crate::kv::entity::event_faults as faults;
                use std::sync::atomic::Ordering::SeqCst;
                // The barrier is process-global test state: park only
                // rr4-namespace stores, and never the delta successor pane
                // (it must decide the same key while the dispossessed
                // holder is parked).
                if self.namespace().starts_with("rr4-")
                    && !(self.namespace().starts_with("rr4-r6-delta-")
                        && self.kv() as *const _ as usize
                            == faults::B.load(SeqCst))
                {
                    faults::park_before_decision().await;
                }
            }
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
            // The decision is persisted into the queue FIRST, claim-fenced:
            // only a holder that still owns the execution right may record
            // the outcome — a holder taken over mid-flight loses this CAS
            // and exits without ever touching the dead-letter store, so a
            // dispossessed holder can never overwrite the new holder's
            // decision. With the decision durable, a failing dead-letter
            // write can never flip the outcome back to replayable backoff
            // bookkeeping (whose expiry would re-execute an already-decided
            // op): the stamped value drives the unbounded, paced backfill,
            // carrying the reasons, attempts and timestamps decided here —
            // never re-derived. If even the stamp fails, the claimed value
            // with its premise remains the durable processing state and
            // recovery owns the outcome (re-execute on unchanged premise,
            // stale close otherwise — a rejection decided only in memory is
            // re-derived safely because the premise is untouched).
            let mut decided = value.clone();
            stamp_decided_outcome(
                &mut decided,
                if rejection { "rejected" } else { "exhausted" },
                error.code(),
                error.message(),
                attempts,
                now_ms,
            );
            match self
                .kv()
                .compare_and_put_entity_revision(SERVICE_EVENTS, key, revision, decided.clone())
                .await
            {
                Ok(Some(_)) => {}
                // The claim was taken over meanwhile: the new holder's
                // premise check decides; our in-memory decision is dropped,
                // never written over theirs.
                Ok(None) => {
                    tracing::warn!(
                        "[STORE] service event {key} lost its claim before its decision; the new holder owns the outcome"
                    );
                    return;
                }
                Err(stamp_error) => {
                    // The stamp write failed as a STORE error (not a CAS
                    // loss): this holder still owns the claim and its
                    // in-memory decision. Dropping the decision here lets
                    // the lease expire and the business op re-execute — a
                    // second unbind for an event that was already decided.
                    // A detached task re-submits the SAME decided value
                    // against the SAME claim revision until it lands or the
                    // takeover is confirmed (the six-round contract for the
                    // live holder); the registry keeps the scan from
                    // claiming the event meanwhile, and the feed itself
                    // moves on so one stuck stamp cannot wedge the events
                    // behind it.
                    decision_resubmits().insert(key.to_string());
                    let kv = std::sync::Arc::clone(&self.kernel.persistence.kv);
                    let key = key.to_string();
                    let revision = *revision;
                    tokio::spawn(async move {
                        let mut attempts = 0usize;
                        loop {
                            match kv
                                .compare_and_put_entity_revision(
                                    SERVICE_EVENTS,
                                    &key,
                                    &revision,
                                    decided.clone(),
                                )
                                .await
                            {
                                Ok(Some(_)) => {
                                    tracing::warn!(
                                        "[STORE] service event {key} decision stamp landed on re-submit {attempts} after {stamp_error}"
                                    );
                                    break;
                                }
                                Ok(None) => {
                                    tracing::warn!(
                                        "[STORE] service event {key} lost its claim before its decision; the new holder owns the outcome"
                                    );
                                    break;
                                }
                                Err(retry_error) => {
                                    attempts += 1;
                                    if attempts % 10 == 1 {
                                        tracing::warn!(
                                            "[STORE] service event {key} decision stamp keeps failing (attempt {attempts}), re-submitting until it lands or the takeover is confirmed: {retry_error}"
                                        );
                                    }
                                    tokio::time::sleep(Duration::from_millis(
                                        DECISION_STAMP_RETRY_DELAY_MS,
                                    ))
                                    .await;
                                }
                            }
                        }
                        decision_resubmits().remove(&key);
                    });
                    return;
                }
            }
            // Dead-letter record: an existing entity is rewritten only
            // through its current revision, so a concurrent writer's record
            // is never clobbered; an absent entity is created.
            match self.write_event_failure_record(key, &record).await {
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
                }
                Err(record_error) => {
                    tracing::warn!(
                        "[STORE] service event {key} decided but its dead-letter record failed, recovery backfills: {record_error}"
                    );
                }
            }
            return;
        }
        // Transient within budget: keep the event queued; the pending value
        // itself carries the failure so waiters and inspectors see progress.
        // The ORIGINAL claim premise stays: the retry must act on the
        // bindings the request first locked, not on whatever a backoff-window
        // rebind put in place (dropping the premise here silently adopted the
        // rebound binding as the request's target). Only the lease stamp is
        // dropped — the retry re-claims right away instead of waiting out a
        // dead holder's lease.
        let mut retried = value.clone();
        if let Some(object) = retried.as_object_mut() {
            object.remove("claim_unix_ms");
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
        match self.write_event_failure_record(key, &record).await {
            Ok(()) => self.cleanup_terminal_event(key).await,
            Err(error) => {
                tracing::warn!(
                    "[STORE] service event {key} decided outcome backfill failed, will retry: {error}"
                );
                // Pace the next attempt on the FRESH queued entity, landed
                // through a revision CAS: a plain put here would overwrite
                // whatever landed between this scan's read and this write.
                let Ok(Some((mut fresh, revision))) = self
                    .kv()
                    .get_entity_with_revision(SERVICE_EVENTS, key)
                    .await
                else {
                    tracing::warn!(
                        "[STORE] service event {key} backfill bookkeeping skipped: the event is gone"
                    );
                    return;
                };
                // Test barrier: pause after the fresh read, before the
                // bookkeeping write, so the regression can let a successor
                // recover and close the event inside this window and prove
                // the revision-CAS below declines to restore a closed key.
                #[cfg(test)]
                let book_paused = if self.namespace().starts_with("rr4-r6-book-") {
                    let paused = crate::kv::entity::event_faults::BOOK_GATE
                        .swap(2, std::sync::atomic::Ordering::SeqCst)
                        == 1;
                    if paused {
                        while crate::kv::entity::event_faults::BOOK_GATE
                            .load(std::sync::atomic::Ordering::SeqCst)
                            < 3
                        {
                            tokio::time::sleep(Duration::from_millis(3)).await;
                        }
                    }
                    paused
                } else {
                    false
                };
                let writes = fresh
                    .get("outcome_write_attempts")
                    .and_then(Value::as_u64)
                    .unwrap_or(0)
                    + 1;
                if let Some(object) = fresh.as_object_mut() {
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
                match self
                    .kv()
                    .compare_and_put_entity_revision(SERVICE_EVENTS, key, &revision, fresh)
                    .await
                {
                    Ok(Some(_)) => {}
                    Ok(None) => tracing::warn!(
                        "[STORE] service event {key} backfill bookkeeping lost its CAS; the next scan repaces"
                    ),
                    Err(put_error) => tracing::warn!(
                        "[STORE] service event {key} backfill bookkeeping also failed: {put_error}"
                    ),
                }
                #[cfg(test)]
                if book_paused {
                    crate::kv::entity::event_faults::BOOK_GATE
                        .store(4, std::sync::atomic::Ordering::SeqCst);
                }
            }
        }
    }

    /// Write the dead-letter record without clobbering a decision another
    /// writer already stored: an existing entity is rewritten only through
    /// its current revision (a conflict exits — the stored record stands;
    /// records for one key carry one decision, so concurrent writers here
    /// are writing the same decided content); an absent entity is created.
    async fn write_event_failure_record(&self, key: &str, record: &Value) -> Result<()> {
        match self
            .kv()
            .get_entity_with_revision(SERVICE_EVENT_FAILURES, key)
            .await?
        {
            Some((_, revision)) => self
                .kv()
                .compare_and_put_entity_revision(
                    SERVICE_EVENT_FAILURES,
                    key,
                    &revision,
                    record.clone(),
                )
                .await
                .map(|_| ())
                .map_err(crate::Error::from),
            None => self
                .kv()
                .put_entity(SERVICE_EVENT_FAILURES, key, record.clone())
                .await
                .map_err(crate::Error::from),
        }
    }

    async fn apply_service_event_value(
        &self,
        key: &str,
        revision: &mut Revision,
        value: &mut Value,
    ) -> Result<()> {
        let op = value
            .get("op")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        match op.as_str() {
            "add" | "update" => {
                let service_name = event_name(value)?;
                let config: ServerConfig = event_field(value, "config")?;
                let assigned = self
                    .register_configured_definition(service_name, &config)
                    .await?;
                self.connect_desired_running_instances(Some(service_name))
                    .await;
                self.sync_mcp_json(service_name, Some(&assigned))?;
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
                let service_name = event_name(value)?.to_owned();
                let scope: ScopeRef = event_field(value, "scope")?;
                if let Some(generation) = committed_sync_of(value, &service_name, &scope) {
                    // Committed-pending resume: the definition commit landed
                    // in an earlier attempt (or under a holder that died
                    // since); finish exactly the owed file/instance sync.
                    // Re-running the business half here would deterministically
                    // reject "not declared" and close the event with the stale
                    // file binding still able to resurrect on the next seed.
                    self.kernel
                        .control
                        .sync_removed_service_scope(self, &service_name, &scope, generation)
                        .await?;
                } else {
                    let generation = self
                        .kernel
                        .control
                        .commit_remove_service_scope(
                            self,
                            &service_name,
                            &scope,
                            value.get("claim_premise"),
                        )
                        .await?;
                    #[cfg(test)]
                    if self.namespace().starts_with("rr4-r6-casloss-") {
                        crate::kv::entity::event_faults::park_after_definition_commit().await;
                    }
                    // The commit landed: persist the pending-sync debt BEFORE
                    // syncing, so a crash in between resumes instead of
                    // resurrecting.
                    self.stamp_committed_sync(key, revision, value, &service_name, generation)
                        .await;
                    self.kernel
                        .control
                        .sync_removed_service_scope(self, &service_name, &scope, generation)
                        .await?;
                }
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

/// The committed-pending stamp of a remove_scope event, when it matches the
/// event's own target: `Some(deleted_generation)` routes the execution to the
/// re-entrant sync half. Anything else (absent, another op's residue, a
/// target that does not match) means no resume — the business half runs.
fn committed_sync_of(value: &Value, service_name: &str, scope: &ScopeRef) -> Option<u64> {
    let stamp = value.get("committed_sync")?;
    let scope_json = serde_json::to_value(scope).ok()?;
    if stamp.get("service_name").and_then(Value::as_str) != Some(service_name) {
        return None;
    }
    if stamp.get("scope") != Some(&scope_json) {
        return None;
    }
    stamp.get("deleted_generation").and_then(Value::as_u64)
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

/// Which bindings an op actually reads and writes — the premise records
/// only those, so an unrelated service added meanwhile does not
/// invalidate a pending unbind it never touches.
pub(crate) enum PremiseScope {
    /// add/update/remove: the target service's whole descriptor set.
    Service(String),
    /// declare_scope/remove_scope: just the target binding.
    Binding { service: String, scope: ScopeRef },
    /// reset_scope: every service's binding for this scope.
    ConfigScope(ScopeRef),
    /// reset_config: everything.
    Config,
}

pub(crate) fn premise_filter(op: &str, value: &Value) -> Result<PremiseScope> {
    match op {
        "add" | "update" | "remove" => Ok(PremiseScope::Service(event_name(value)?.to_string())),
        "declare_scope" | "remove_scope" => Ok(PremiseScope::Binding {
            service: event_name(value)?.to_string(),
            scope: event_field(value, "scope")?,
        }),
        "reset_scope" => Ok(PremiseScope::ConfigScope(event_field(value, "scope")?)),
        "reset_config" => Ok(PremiseScope::Config),
        other => Err(Error::new(
            FailureCode::InvalidInput,
            format!("unknown service event op: {other}"),
        )),
    }
}

/// Stable string form of a scope: the premise entry tag and the
/// generation-counter key suffix.
pub(crate) fn scope_tag(scope: &ScopeRef) -> String {
    match scope {
        ScopeRef::Store => "store".to_string(),
        ScopeRef::Agent { agent_id } => format!("agent:{agent_id}"),
    }
}

fn scope_entry(scope: &ScopeRef, descriptor: &ScopeDescriptor) -> Value {
    serde_json::json!({
        "scope": scope_tag(scope),
        "generation": descriptor.generation,
        "revision": descriptor.revision.max(1),
    })
}

/// The generation the request locked for one binding, from its claim
/// premise. `None` when the premise does not cover the binding (an event
/// claimed before this premise format existed) — the remove then proceeds
/// without the generation fence, still CAS-committed.
pub(crate) fn premise_generation(
    premise: &Value,
    service_name: &str,
    scope: &ScopeRef,
) -> Option<u64> {
    let tag = scope_tag(scope);
    premise.as_array()?.iter().find_map(|entry| {
        if entry.get("service").and_then(Value::as_str) != Some(service_name) {
            return None;
        }
        entry
            .get("scopes")?
            .as_array()?
            .iter()
            .find_map(|declared| {
                if declared.get("scope").and_then(Value::as_str) != Some(tag.as_str()) {
                    return None;
                }
                declared.get("generation").and_then(Value::as_u64)
            })
    })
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
