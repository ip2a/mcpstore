use std::collections::HashMap;
use std::time::Instant;

use crate::kv::{models, serializer, KvError, KvLayerManager, Result};

/// Test-only fault injection for the service-event reliability probes
/// (`rr4-` namespaces only; compiled out of production builds).
#[cfg(test)]
pub(crate) mod event_faults {
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    use std::time::Duration;

    use serde_json::Value;

    use super::{KvError, KvLayerManager, Result};

    /// Fail dead-letter (`service_event_failures`) puts.
    pub const FAIL_DL: usize = 1;
    /// Fail decision-stamp CAS puts (outcome rejected/exhausted) on the queue.
    pub const FAIL_STAMP: usize = 2;
    /// Fail backfill bookkeeping puts (`outcome_write_attempts`) on the queue.
    pub const FAIL_BOOK: usize = 4;
    /// Delay delivery of consumer B's read of a pending remove_scope value
    /// until the flag clears, so B acts on a pre-decision snapshot.
    pub const HOLD_B: usize = 8;

    pub static MODE: AtomicUsize = AtomicUsize::new(0);
    pub static DL: AtomicUsize = AtomicUsize::new(0);
    pub static STAMP: AtomicUsize = AtomicUsize::new(0);
    pub static BOOK: AtomicUsize = AtomicUsize::new(0);
    /// Business unbind invocations, incremented by the scope.rs probe.
    pub static CALLS: AtomicUsize = AtomicUsize::new(0);
    /// KvLayerManager pointer identifying the consumer instance probed as B.
    pub static B: AtomicUsize = AtomicUsize::new(0);
    /// The successor's generation allocation is parked after the counter
    /// moved but before the declare publishes anything (rr4-r6-gap-
    /// namespaces only).
    pub static GAP_ALLOC_PARKED: AtomicUsize = AtomicUsize::new(0);
    /// 1 = park the allocation in that window; 0 releases it.
    pub static HOLD_GAP_ALLOC: AtomicUsize = AtomicUsize::new(0);
    /// 1 once B is holding its stale read (the two-consumer barrier).
    pub static HELD: AtomicUsize = AtomicUsize::new(0);
    /// 1 = park an unbind holder between its definition CAS commit and its
    /// post-commit half; 0 releases it.
    pub static HOLD_UNBIND: AtomicUsize = AtomicUsize::new(0);
    /// 1 once a holder actually parked (the takeover barrier).
    pub static UNBIND_PARKED: AtomicUsize = AtomicUsize::new(0);
    /// Backfill bookkeeping barrier: 1 armed → 2 paused after the fresh
    /// queue read → 3 released → 4 bookkeeping attempt finished.
    pub static BOOK_GATE: AtomicUsize = AtomicUsize::new(0);
    /// `finished_unix_ms` of the first decision-stamp CAS attempt (the
    /// live holder's in-memory decision moment).
    pub static FIRST_FINISHED: std::sync::atomic::AtomicI64 =
        std::sync::atomic::AtomicI64::new(0);
    /// Set once the dispossessed holder's processing frame has returned.
    pub static OLD_DONE: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);
    /// Durable writes observed from the OLD holder after a successor won
    /// (must stay zero: the dispossessed holder writes nothing).
    pub static OLD_WRITES: AtomicUsize = AtomicUsize::new(0);

    pub fn reset() {
        for counter in [
            &MODE,
            &DL,
            &STAMP,
            &BOOK,
            &CALLS,
            &B,
            &HELD,
            &HOLD_UNBIND,
            &UNBIND_PARKED,
            &BOOK_GATE,
            &OLD_WRITES,
            &GAP_ALLOC_PARKED,
            &HOLD_GAP_ALLOC,
        ] {
            counter.store(0, SeqCst);
        }
        FIRST_FINISHED.store(0, SeqCst);
        OLD_DONE.store(false, SeqCst);
    }

    /// Record every durable write on the delta namespaces so the
    /// regressions can prove the dispossessed holder wrote nothing after a
    /// successor won the same key.
    pub fn observe_writes(kv: &KvLayerManager, ty: &str, key: &str, op: &str) {
        if kv.namespace().starts_with("rr4-r6-delta-")
            && B.load(SeqCst) != 0
            && (ty == "service_event_failures" || (ty == "service_events" && op == "delete"))
        {
            let from_b = kv as *const KvLayerManager as usize == B.load(SeqCst);
            if !from_b && !OLD_DONE.load(SeqCst) {
                OLD_WRITES.fetch_add(1, SeqCst);
            }
            eprintln!(
                "[rr4] writer={} op={op} ty={ty} key={key}",
                if from_b { "B" } else { "A" }
            );
        }
    }

    /// Dispossessed-holder barrier: the rejecting holder parks after its
    /// in-memory decision but before the decision stamp, so the regression
    /// can let the claim lease lapse, have a second consumer take over and
    /// close the event, and only then release the dispossessed holder.
    pub(crate) async fn park_before_decision() {
        if HOLD_UNBIND.load(SeqCst) == 0 {
            return;
        }
        UNBIND_PARKED.store(1, SeqCst);
        while HOLD_UNBIND.load(SeqCst) != 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    /// Takeover barrier: the unbind holder parks right after its definition
    /// CAS landed so the regression can rebuild the binding inside the window
    /// before the holder's post-commit half runs.
    pub(crate) async fn park_after_definition_commit() {
        if HOLD_UNBIND.load(SeqCst) == 0 {
            return;
        }
        UNBIND_PARKED.store(1, SeqCst);
        while HOLD_UNBIND.load(SeqCst) != 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    /// Allocation-gap barrier: the declare parks right after the counter
    /// moved to its next value, before it publishes descriptor, file or
    /// instance anywhere, so the regression can commit a removal inside
    /// the gap and prove the debt names the generation the commit
    /// actually deleted.
    pub(crate) async fn park_gap_alloc() {
        if HOLD_GAP_ALLOC.load(SeqCst) == 0 {
            return;
        }
        GAP_ALLOC_PARKED.store(1, SeqCst);
        while HOLD_GAP_ALLOC.load(SeqCst) != 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    /// Intercept plain puts: dead-letter writes (with the B barrier) and
    /// backfill bookkeeping writes.
    pub(crate) async fn intercept_put(entity_type: &str, key: &str, _value: &Value) -> Result<()> {
        let mode = MODE.load(SeqCst);
        let (counter, bit) = if entity_type == "service_event_failures" {
            // Barrier: while the probe wants B to hold a stale read, the
            // rejecting producer's dead-letter write must not complete (and
            // let the decision stamp land) before B has actually read the
            // pre-decision value.
            if mode & HOLD_B != 0 && HELD.load(SeqCst) == 0 {
                tokio::time::timeout(Duration::from_secs(5), async {
                    while HELD.load(SeqCst) == 0 {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                })
                .await
                .expect("B did not read a pending value");
            }
            (&DL, FAIL_DL)
        } else {
            return Ok(());
        };
        let n = counter.fetch_add(1, SeqCst) + 1;
        let injected = mode & bit != 0;
        if n <= 3 || !injected {
            eprintln!("[rr4] put {entity_type} {key} bit={bit} n={n} injected={injected}");
        }
        if injected {
            return Err(KvError::Store(format!(
                "rr4 injected {entity_type} bit={bit}"
            )));
        }
        Ok(())
    }

    /// Intercept CAS puts: decision stamps (rejected/exhausted). Under the
    /// two-consumer barrier the decision stamp also waits for B to be HOLDING
    /// its pre-decision snapshot: the stamp is the first durable step, so the
    /// barrier must anchor on it (B's delayed read only recognizes undecided
    /// values).
    pub(crate) async fn intercept_cas(
        entity_type: &str,
        key: &str,
        value: &Value,
    ) -> Result<()> {
        // Backfill bookkeeping CAS (checked first: a stamped bookkeeping
        // value carries the decided `outcome` too).
        if entity_type == "service_events" && value.get("outcome_write_attempts").is_some() {
            let injected = MODE.load(SeqCst) & FAIL_BOOK != 0;
            if injected {
                let n = BOOK.fetch_add(1, SeqCst) + 1;
                eprintln!("[rr4] cas bookkeeping {key} n={n} injected=true");
                return Err(KvError::Store(format!("rr4 injected bookkeeping n={n}")));
            }
            return Ok(());
        }
        if entity_type == "service_events"
            && matches!(value["outcome"].as_str(), Some("rejected" | "exhausted"))
            && MODE.load(SeqCst) & HOLD_B != 0
            && HELD.load(SeqCst) == 0
        {
            tokio::time::timeout(Duration::from_secs(5), async {
                while HELD.load(SeqCst) == 0 {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .expect("B did not read a pending value before the decision stamp");
        }
        if entity_type == "service_events"
            && matches!(value["outcome"].as_str(), Some("rejected" | "exhausted"))
            && MODE.load(SeqCst) & FAIL_STAMP != 0
        {
            // Stay armed until the probe clears the mode: the live holder
            // re-submits its stamp on a store error, and the outage must
            // keep the claim premise observable for the whole retry ring.
            let n = STAMP.fetch_add(1, SeqCst) + 1;
            eprintln!("[rr4] cas stamp {key} n={n} injected=true");
            return Err(KvError::Store(format!("rr4 injected stamp n={n}")));
        }
        Ok(())
    }

    /// Delay B's delivery of a pending (undecided) remove_scope value until
    /// HOLD_B clears, so B resumes holding a pre-decision snapshot.
    pub(crate) async fn intercept_get(manager: &KvLayerManager, key: &str, read: &(Value, openkeyv::Revision)) {
        let (read_value, _) = read;
        if manager.namespace().starts_with("rr4-")
            && read_value["op"] == "remove_scope"
            && read_value.get("outcome").is_none()
            && MODE.load(SeqCst) & HOLD_B != 0
            && manager as *const KvLayerManager as usize == B.load(SeqCst)
        {
            eprintln!("[rr4] B obtained real get {key}, delaying delivery");
            HELD.store(1, SeqCst);
            while MODE.load(SeqCst) & HOLD_B != 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            eprintln!("[rr4] B returning previously read value {key}");
        }
    }
}

impl KvLayerManager {
    pub async fn put_entity(
        &self,
        entity_type: &str,
        key: &str,
        value: serde_json::Value,
    ) -> Result<()> {
        #[cfg(test)]
        super::test_hooks::fault_gate(self, "entity", entity_type, key, &value).await?;
        #[cfg(test)]
        if entity_type.starts_with("service_event") && self.namespace().starts_with("rr4-") {
            event_faults::observe_writes(self, entity_type, key, "put");
            event_faults::intercept_put(entity_type, key, &value).await?;
        }
        self.ensure_current_schema().await?;
        if !value.is_object() {
            return Err(KvError::NotAnObject(format!(
                "entity_type={entity_type}, key={key}"
            )));
        }
        Self::validate_entity_type(entity_type)?;
        let collection = self.entity_collection(entity_type);
        let started_at = Instant::now();
        let (_route, store) = self.write_store().await;
        let result = store.put(key, value, &collection).await;
        self.record_request(started_at, None, result.is_ok());
        result
    }

    pub async fn compare_and_put_entity(
        &self,
        entity_type: &str,
        key: &str,
        expected_version: Option<u64>,
        value: serde_json::Value,
    ) -> Result<()> {
        #[cfg(test)]
        super::test_hooks::fault_gate(self, "entity", entity_type, key, &value).await?;
        self.ensure_current_schema().await?;
        if !value.is_object() {
            return Err(KvError::NotAnObject(format!(
                "entity_type={entity_type}, key={key}"
            )));
        }
        Self::validate_entity_type(entity_type)?;
        let collection = self.entity_collection(entity_type);
        let started_at = Instant::now();
        let (_route, store) = self.write_store().await;
        let result = store
            .compare_and_put(key, expected_version, value, &collection)
            .await;
        self.record_request(started_at, None, result.is_ok());
        result
    }

    pub async fn get_entity(
        &self,
        entity_type: &str,
        key: &str,
    ) -> Result<Option<serde_json::Value>> {
        #[cfg(test)]
        super::test_hooks::read_fault_gate(self, entity_type, key).await?;
        self.ensure_current_schema().await?;
        Self::validate_entity_type(entity_type)?;
        let collection = self.entity_collection(entity_type);
        let started_at = Instant::now();
        let result = self.active_store().get(key, &collection).await;
        let hit = result.as_ref().ok().map(|value| value.is_some());
        self.record_request(started_at, hit, result.is_ok());
        result
    }

    /// Entity read paired with its store revision, observed atomically:
    /// callers that rewrite an entity only through its current revision
    /// start from this instead of a value the revision has already
    /// outlived. The revision also feeds
    /// [`Self::compare_and_put_entity_revision`]: a CAS built on it succeeds
    /// only while no other writer has touched the key.
    pub async fn get_entity_with_revision(
        &self,
        entity_type: &str,
        key: &str,
    ) -> Result<Option<(serde_json::Value, openkeyv::Revision)>> {
        #[cfg(test)]
        super::test_hooks::read_fault_gate(self, entity_type, key).await?;
        self.ensure_current_schema().await?;
        Self::validate_entity_type(entity_type)?;
        let collection = self.entity_collection(entity_type);
        let started_at = Instant::now();
        let result = self.active_store().get_with_revision(key, &collection).await;
        #[cfg(test)]
        if entity_type == "service_events" && self.namespace().starts_with("rr4-") {
            if let Ok(Some(read)) = &result {
                event_faults::intercept_get(self, key, read).await;
            }
        }
        let hit = result.as_ref().ok().map(|value| value.is_some());
        self.record_request(started_at, hit, result.is_ok());
        result
    }

    /// Put only while the stored entry still carries `expected`'s revision.
    /// Returns the fresh revision on success, `None` on conflict.
    pub async fn compare_and_put_entity_revision(
        &self,
        entity_type: &str,
        key: &str,
        expected: &openkeyv::Revision,
        value: serde_json::Value,
    ) -> Result<Option<openkeyv::Revision>> {
        #[cfg(test)]
        event_faults::observe_writes(self, entity_type, key, "cas");
        #[cfg(test)]
        if entity_type == "service_events" && self.namespace().starts_with("rr4-") {
            // Live-holder decision moment for the epsilon/delta regressions:
            // capture the first decision stamp attempt's finished time so
            // the tests can prove the same holder preserved its decision
            // (no business re-execution, no time drift).
            if value.get("outcome").and_then(serde_json::Value::as_str) == Some("rejected")
                && (self.namespace().starts_with("rr4-r6-epsilon-")
                    || self.namespace().starts_with("rr4-r6-delta-"))
            {
                use std::sync::atomic::Ordering::SeqCst as CaptureSeq;
                let now = value["finished_unix_ms"].as_i64().unwrap_or(0);
                let _ = event_faults::FIRST_FINISHED.compare_exchange(
                    0,
                    now,
                    CaptureSeq,
                    CaptureSeq,
                );
                eprintln!("[rr4] decision CAS attempt {key}");
            }
            // Test fault-probe: reject the committed-sync stamp as a
            // transient store failure, so the regressions can prove the
            // in-flight event value still carries the committed-pending
            // debt into its backoff write (rr4-r6-nostamp- namespaces
            // only; the conditions self-limit once attempts or an
            // outcome appear on the value).
            if self.namespace().starts_with("rr4-r6-nostamp-")
                && value.get("committed_sync").is_some()
                && value.get("outcome").is_none()
                && value.get("attempts").is_none()
            {
                eprintln!("[rr4] reject committed_sync CAS key={key}");
                return Err(KvError::Store(
                    "test fault: committed_sync stamp write failed".into(),
                ));
            }
            event_faults::intercept_cas(entity_type, key, &value).await?;
        }
        self.ensure_current_schema().await?;
        if !value.is_object() {
            return Err(KvError::NotAnObject(format!(
                "entity_type={entity_type}, key={key}"
            )));
        }
        Self::validate_entity_type(entity_type)?;
        let collection = self.entity_collection(entity_type);
        let started_at = Instant::now();
        let (_route, store) = self.write_store().await;
        let result = store
            .compare_and_put_revision(key, expected, value, &collection)
            .await;
        self.record_request(started_at, None, result.is_ok());
        result
    }

    /// Delete an entity only while it still carries `expected`'s revision.
    /// `Ok(false)` covers both "entity absent" and "rewritten by another
    /// writer": in neither case does this caller provably own the key's
    /// world, so destructive follow-ups (live teardown, projection cleanup)
    /// must be skipped rather than forced.
    pub async fn compare_and_delete_entity_revision(
        &self,
        entity_type: &str,
        key: &str,
        expected: &openkeyv::Revision,
    ) -> Result<bool> {
        let Some((_, revision)) = self.get_entity_with_revision(entity_type, key).await? else {
            return Ok(false);
        };
        if &revision != expected {
            return Ok(false);
        }
        Self::validate_entity_type(entity_type)?;
        let collection = self.entity_collection(entity_type);
        let started_at = Instant::now();
        let (_route, store) = self.write_store().await;
        let result = store
            .compare_and_delete_revision(key, &revision, &collection)
            .await;
        self.record_request(started_at, Some(result.is_ok()), result.is_ok());
        result
    }

    /// Batched entity read: values come back in key order, absent keys as
    /// `None`. One store round trip instead of one per key — the listing
    /// paths hydrate whole tool sets through this.
    pub async fn get_entities_many(
        &self,
        entity_type: &str,
        keys: &[String],
    ) -> Result<Vec<Option<serde_json::Value>>> {
        self.ensure_current_schema().await?;
        Self::validate_entity_type(entity_type)?;
        let collection = self.entity_collection(entity_type);
        let started_at = Instant::now();
        let result = self.active_store().get_many(keys, &collection).await;
        let hit = result
            .as_ref()
            .ok()
            .map(|values| values.iter().any(Option::is_some));
        self.record_request(started_at, hit, result.is_ok());
        result
    }

    pub async fn delete_entity(&self, entity_type: &str, key: &str) -> Result<()> {
        #[cfg(test)]
        super::test_hooks::delete_fault_gate(self, "entity", entity_type, key).await?;
        #[cfg(test)]
        event_faults::observe_writes(self, entity_type, key, "delete");
        self.ensure_current_schema().await?;
        Self::validate_entity_type(entity_type)?;
        let collection = self.entity_collection(entity_type);
        let started_at = Instant::now();
        let (_route, store) = self.write_store().await;
        let result = store.delete(key, &collection).await;
        self.record_request(started_at, None, result.is_ok());
        result
    }

    /// Atomically take one entity: exactly one caller gets the value.
    pub async fn claim_entity(
        &self,
        entity_type: &str,
        key: &str,
    ) -> Result<Option<serde_json::Value>> {
        self.ensure_current_schema().await?;
        Self::validate_entity_type(entity_type)?;
        let collection = self.entity_collection(entity_type);
        let started_at = Instant::now();
        let (_route, store) = self.write_store().await;
        let result = store.claim(key, &collection).await;
        let hit = result.as_ref().ok().map(|value| value.is_some());
        self.record_request(started_at, hit, result.is_ok());
        result
    }

    pub async fn get_all_entities_async(
        &self,
        entity_type: &str,
    ) -> Result<HashMap<String, serde_json::Value>> {
        #[cfg(test)]
        super::test_hooks::read_fault_gate(self, entity_type, "").await?;
        Self::validate_entity_type(entity_type)?;
        let collection = self.entity_collection(entity_type);
        self.get_all_from_collection(&collection).await
    }

    // get_all_entities_sync is intentionally omitted from async Rust core;
    // sync wrappers live in the PyO3 layer or caller bridges.

    pub async fn create_agent(&self, agent_id: &str, created_time: i64) -> Result<()> {
        if agent_id.is_empty() {
            return Err(KvError::Validation("Agent ID cannot be empty".into()));
        }
        // Reserve "all" as a system scope name
        if agent_id.eq_ignore_ascii_case("all") {
            return Err(KvError::Validation(
                "Agent ID 'all' is reserved for system use".into(),
            ));
        }
        if self.get_entity("agents", agent_id).await?.is_some() {
            return Err(KvError::Validation(format!(
                "Agent already exists: agent_id={agent_id}"
            )));
        }
        let entity = models::AgentEntity {
            agent_id: agent_id.to_string(),
            created_time,
            last_active: created_time,
        };
        let value = serializer::to_value(&entity)?;
        self.put_entity("agents", agent_id, value).await?;
        tracing::info!("[KV] [AGENT] Created Agent entity: agent_id={agent_id}");
        Ok(())
    }

    pub async fn get_agent(&self, agent_id: &str) -> Result<Option<serde_json::Value>> {
        if agent_id.is_empty() {
            return Err(KvError::Validation("Agent ID cannot be empty".into()));
        }
        self.get_entity("agents", agent_id).await
    }
}
