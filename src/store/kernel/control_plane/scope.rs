use serde_json::Value;

use crate::config::ScopeDescriptor;
use crate::kv::collections::BINDING_GENERATIONS;
use crate::kv::models::ServiceDefinitionEntity;
use crate::kv::KvError;
use crate::service::panel_feed::{premise_generation, SERVICE_SYNC_DEBTS};
use crate::store::prelude::*;
use crate::store::{ControlPlane, MCPStore};

impl ControlPlane {
    pub async fn declare_service_scope(
        &self,
        store: &MCPStore,
        service_name: &str,
        scope: &ScopeRef,
        descriptor: ScopeDescriptor,
    ) -> Result<InstanceId> {
        let instance_id =
            ServiceInstanceKey::new(service_name.to_string(), scope.clone()).instance_id();
        if store.definition_from_kv(service_name).await?.is_none()
            && !store.seed_file_has_service(service_name)
        {
            return Err(Error::new(
                FailureCode::ServiceNotFound,
                service_name.to_string(),
            ));
        }
        store
            .put_service_event(serde_json::json!({
                "op": "declare_scope",
                "service_name": service_name,
                "scope": scope,
                "descriptor": descriptor,
            }))
            .await?;
        Ok(instance_id)
    }

    pub(crate) async fn apply_declare_service_scope(
        &self,
        store: &MCPStore,
        service_name: &str,
        scope: &ScopeRef,
        mut descriptor: ScopeDescriptor,
    ) -> Result<InstanceId> {
        // Serial ownership domain: the whole declare mutation (generation
        // allocation, file save, definition projection, instance registration)
        // excludes the committed-removal sweep of the same binding, so a
        // re-declare can never interleave with a teardown between its
        // ownership proof and its deletes.
        let binding_lock = self.binding_scope_lock(service_name, scope);
        let _binding_section = binding_lock.lock().await;
        let instance_id =
            ServiceInstanceKey::new(service_name.to_string(), scope.clone()).instance_id();

        let mut config = store.show_config_entry().await?;
        let server = config
            .mcp_servers
            .get_mut(service_name)
            .ok_or_else(|| Error::new(FailureCode::ServiceNotFound, service_name.to_string()))?;
        server.ensure_native_scopes();
        let extension = server
            .mcpstore
            .as_mut()
            .expect("ensure_native_scopes must materialize _mcpstore");
        // handshake_mode is a definition-level override, not per-scope: pull it
        // out of the descriptor before storing so it does not leak into scope
        // state, then apply it to the definition extension below.
        let handshake_override = descriptor.handshake_mode.take();
        // This revision tracks the config applied by the live connection. Lifecycle
        // policy is read from the definition at decision time, not at handshake.
        descriptor.revision = match extension.scopes.descriptor(scope) {
            Some(existing) if existing.config == descriptor.config => existing.revision.max(1),
            Some(existing) => existing.revision.max(1).saturating_add(1),
            None => 1,
        };
        // Every declare — including an identical-content re-declare — takes a
        // fresh generation: it is the write epoch queued unbinds fence on, so
        // it must change whenever the binding's owner rewrites the descriptor,
        // and it is never reused (see next_binding_generation).
        descriptor.generation =
            self.next_binding_generation(store, service_name, scope).await?;
        let policy_only = extension.scopes.descriptor(scope).is_some_and(|existing| {
            existing.config == descriptor.config && existing.lifecycle != descriptor.lifecycle
        }) && handshake_override.is_none_or(|mode| Some(mode) == extension.handshake_mode);
        if let Some(mode) = handshake_override {
            extension.handshake_mode = Some(mode);
        }
        match scope {
            ScopeRef::Store => extension.scopes.store = Some(descriptor),
            ScopeRef::Agent { agent_id } => {
                extension.scopes.agents.insert(agent_id.clone(), descriptor);
            }
        }

        let server = server.clone();
        if store.kernel.runtime.sync_config_file {
            store.kernel.control.config_manager.save(&config)?;
        }

        if policy_only {
            // No instance projection changed. In particular, don't replace a live
            // registry entry with a snapshot racing a concurrent tool refresh.
            store
                .sync_definition_projection(service_name, &server, chrono::Utc::now().timestamp())
                .await?;
            return Ok(instance_id);
        }
        let effective_config = server
            .effective_config(scope)
            .map_err(|message| Error::new(FailureCode::ConfigInvalid, message))?;
        let transport = effective_config
            .get("transport")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| {
                if effective_config.contains_key("url") {
                    "streamable-http".to_string()
                } else if effective_config.contains_key("command") {
                    "stdio".to_string()
                } else {
                    "unknown".to_string()
                }
            });
        let url = effective_config
            .get("url")
            .and_then(Value::as_str)
            .map(str::to_string);
        let command = effective_config
            .get("command")
            .and_then(Value::as_str)
            .map(str::to_string);
        let previous = store
            .kernel
            .control
            .registry
            .find_instance(instance_id)
            .await;
        let now = chrono::Utc::now().timestamp();
        let instance = ServiceInstance {
            instance_id,
            service_name: service_name.to_string(),
            scope: scope.clone(),
            transport,
            url,
            command,
            tools: previous
                .as_ref()
                .map(|instance| instance.tools.clone())
                .unwrap_or_default(),
            effective_config,
            config_revision: ConfigRevision {
                base_revision: server.definition_revision(),
                scope_revision: server.scope_revision(scope).unwrap_or(1),
            },
            applied_config_revision: previous
                .as_ref()
                .and_then(|instance| instance.applied_config_revision),
            added_time: previous
                .as_ref()
                .map(|instance| instance.added_time)
                .unwrap_or(now),
        };
        store
            .kernel
            .control
            .registry
            .register_instance(instance)
            .await;
        store
            .sync_definition_projection(service_name, &server, now)
            .await?;
        store.upsert_instance_projection(instance_id).await?;
        Ok(instance_id)
    }

    /// Next never-before-used generation for one binding, from its
    /// `binding_generations` counter entity. First write is create-if-absent
    /// (generation 1); later increments go through a revision CAS so two
    /// concurrent declares serialize (the loser re-reads and retries). The
    /// counter survives reset — it is execution metadata, not user state —
    /// so a generation value is never reused across delete, rebuild or
    /// restart, which is the property a queued unbind's fence relies on.
    pub(crate) async fn next_binding_generation(
        &self,
        store: &MCPStore,
        service_name: &str,
        scope: &ScopeRef,
    ) -> Result<u64> {
        let scope_tag = match scope {
            ScopeRef::Store => "store".to_string(),
            ScopeRef::Agent { agent_id } => format!("agent:{agent_id}"),
        };
        let key = format!("{service_name}:{scope_tag}");
        let fresh = serde_json::json!({ "generation": 1 });
        for _ in 0..5 {
            match store
                .kv()
                .compare_and_put_entity(
                    BINDING_GENERATIONS,
                    &key,
                    None,
                    fresh.clone(),
                )
                .await
            {
                Ok(()) => return Ok(1),
                Err(KvError::Conflict(_)) => {}
                Err(error) => return Err(Error::from(error)),
            }
            let (value, revision) = store
                .kv()
                .get_entity_with_revision(BINDING_GENERATIONS, &key)
                .await?
                .ok_or_else(|| {
                    Error::new(
                        FailureCode::Internal,
                        format!(
                            "binding generation counter '{key}' vanished between a conflicting create and its read"
                        ),
                    )
                })?;
            // Strict counter decode: an entity that exists but does not carry
            // an explicit generation >= 1 is corruption — guessing a value
            // here could re-issue a generation some earlier binding already
            // used, which is exactly the reuse the fence exists to prevent.
            // Refuse loudly instead of inventing an identity.
            let current = value.get("generation").and_then(Value::as_u64).ok_or_else(|| {
                Error::new(
                    FailureCode::Internal,
                    format!(
                        "binding generation counter '{key}' does not carry an explicit u64 generation; refusing to allocate a possibly-reused identity"
                    ),
                )
            })?;
            if current == 0 {
                return Err(Error::new(
                    FailureCode::Internal,
                    format!(
                        "binding generation counter '{key}' holds generation 0; the counter must always hold the last allocated generation >= 1"
                    ),
                ));
            }
            let next = current.checked_add(1).ok_or_else(|| {
                Error::new(
                    FailureCode::Internal,
                    format!("binding generation counter '{key}' is exhausted"),
                )
            })?;
            match store
                .kv()
                .compare_and_put_entity_revision(
                    BINDING_GENERATIONS,
                    &key,
                    &revision,
                    serde_json::json!({ "generation": next }),
                )
                .await
            {
                Ok(Some(_)) => {
                    // Test seam: park after the counter moved but before the
                    // new generation is published anywhere, so regressions
                    // can commit a removal inside the allocation gap
                    // (rr4-r6-gap- namespaces only).
                    #[cfg(test)]
                    if store.namespace().starts_with("rr4-r6-gap-") {
                        crate::kv::entity::event_faults::park_gap_alloc().await;
                    }
                    return Ok(next);
                }
                Ok(None) => {} // raced another declare; re-read and retry
                Err(KvError::Conflict(_)) => {}
                Err(error) => return Err(Error::from(error)),
            }
        }
        Err(Error::new(
            FailureCode::Internal,
            format!("binding generation counter '{key}' stayed contended"),
        ))
    }

    /// Read-only view of one scope descriptor (`None` when the scope is not
    /// declared). Lets clients echo back settings they must not lose on a
    /// full-descriptor write, e.g. the edit form passing `lifecycle` through.
    pub async fn get_service_scope_descriptor(
        &self,
        store: &MCPStore,
        service_name: &str,
        scope: &ScopeRef,
    ) -> Result<Option<ScopeDescriptor>> {
        let config = store.show_config_entry().await?;
        let Some(server) = config.mcp_servers.get(service_name) else {
            return Err(Error::new(
                FailureCode::ServiceNotFound,
                service_name.to_string(),
            ));
        };
        Ok(server
            .mcpstore
            .as_ref()
            .and_then(|extension| extension.scopes.descriptor(scope))
            .cloned())
    }

    /// Writes the scope's `auth` member and `auth_method` intent without
    /// touching anything else on that scope (other config keys, lifecycle) or
    /// the definition. This is the first-login write path: a user click opts a
    /// single scope into OAuth, and every pre-existing scope setting survives.
    /// `None` auth removes the grant (switching to a header-based or
    /// no-authentication method must not leave a stale OAuth grant behind).
    /// Payloads are validated here so an invalid config fails at the trust
    /// boundary instead of poisoning the descriptor.
    pub async fn patch_service_scope_auth(
        &self,
        store: &MCPStore,
        service_name: &str,
        scope: &ScopeRef,
        auth: Option<serde_json::Value>,
        auth_method: Option<crate::auth::AuthMethod>,
    ) -> Result<InstanceId> {
        if let Some(auth) = &auth {
            if serde_json::from_value::<crate::config::AuthConfig>(auth.clone()).is_err() {
                return Err(Error::new(
                    FailureCode::ConfigInvalid,
                    format!("auth config for service '{service_name}' is not a valid AuthConfig"),
                ));
            }
        }
        let config = store.show_config_entry().await?;
        let server = config
            .mcp_servers
            .get(service_name)
            .ok_or_else(|| Error::new(FailureCode::ServiceNotFound, service_name.to_string()))?;
        let mut descriptor = server
            .mcpstore
            .as_ref()
            .and_then(|extension| extension.scopes.descriptor(scope))
            .cloned()
            .unwrap_or_default();
        match auth {
            Some(auth) => {
                descriptor.config.insert("auth".to_string(), auth);
            }
            None => {
                descriptor.config.remove("auth");
            }
        }
        if let Some(method) = auth_method {
            descriptor
                .config
                .insert("auth_method".to_string(), serde_json::json!(method));
        }
        drop(config);
        self.apply_declare_service_scope(store, service_name, scope, descriptor)
            .await
    }

    pub async fn remove_service_scope(
        &self,
        store: &MCPStore,
        service_name: &str,
        scope: &ScopeRef,
    ) -> Result<()> {
        store
            .put_service_event(serde_json::json!({
                "op": "remove_scope",
                "service_name": service_name,
                "scope": scope,
            }))
            .await
    }

    /// Business half of an unbind: verify the request still owns the binding
    /// it locked (generation premise) and commit the removal through a
    /// revision CAS. The commit writes its own durable sync-debt record
    /// naming exactly the generation it deleted — the only moment that
    /// generation is known for certain — so the owed file/instance sync
    /// survives any crash, takeover or scheduling delay. Returns the
    /// generation this commit deleted; the caller still stamps the event
    /// queue's `committed_sync` (the resume pointer) and runs
    /// [`Self::sync_removed_service_scope`].
    pub(crate) async fn commit_remove_service_scope(
        &self,
        store: &MCPStore,
        service_name: &str,
        scope: &ScopeRef,
        premise: Option<&Value>,
    ) -> Result<u64> {
        #[cfg(test)]
        if store.namespace().starts_with("rr4-") {
            // Test fault-probe: count business unbind invocations so the
            // reliability regressions can assert "no third unbind".
            use std::sync::atomic::Ordering::SeqCst;
            let calls = crate::kv::entity::event_faults::CALLS.fetch_add(1, SeqCst) + 1;
            let pane = if store.kv() as *const _ as usize
                == crate::kv::entity::event_faults::B.load(SeqCst)
            {
                "B"
            } else {
                "A"
            };
            eprintln!("[rr4] apply_remove_service_scope #{calls} pane={pane} svc={service_name} scope={scope:?}");
        }
        let mut config = store.show_config_entry().await?;
        let server = config
            .mcp_servers
            .get_mut(service_name)
            .ok_or_else(|| Error::new(FailureCode::ServiceNotFound, service_name.to_string()))?;
        server.ensure_native_scopes();
        let extension = server
            .mcpstore
            .as_mut()
            .expect("ensure_native_scopes must materialize _mcpstore");
        let removed = match scope {
            ScopeRef::Store => extension.scopes.store.take(),
            ScopeRef::Agent { agent_id } => extension.scopes.agents.remove(agent_id),
        };
        if removed.is_none() {
            // Deterministic rejection: the binding is already gone. A business
            // code (not Internal) lets the event consumer close the event with
            // this exact reason instead of retrying it forever.
            return Err(Error::new(
                FailureCode::ConfigConflict,
                format!("Scope {scope:?} is not declared for service '{service_name}'"),
            ));
        }

        // The KV definition entity is the authoritative write: verify the
        // request still owns the binding it locked (same generation) and
        // commit the removal through a revision CAS, so a stale event that
        // raced a delete/rebuild — where revisions restart — cannot tear
        // down the newer binding it was written to refuse.
        let expected_generation = premise
            .map(|premise| {
                premise_generation(premise, service_name, scope).ok_or_else(|| {
                    Error::new(
                        FailureCode::ConfigConflict,
                        format!(
                            "the unbind premise does not cover the {scope:?} binding of service '{service_name}'"
                        ),
                    )
                })
            })
            .transpose()?;
        let mut committed = false;
        // The generation this holder's commit actually deleted, captured from
        // the descriptor verified against the premise inside the CAS loop.
        let mut deleted_generation = 0u64;
        for _ in 0..3 {
            let Some((entity, revision)) = store
                .kv()
                .get_entity_with_revision("service_definitions", service_name)
                .await?
            else {
                return Err(Error::new(
                    FailureCode::ServiceNotFound,
                    format!("Service '{service_name}' is not registered"),
                ));
            };
            let mut definition: ServiceDefinitionEntity =
                serde_json::from_value(entity).map_err(|error| {
                    Error::new(
                        FailureCode::ConfigInvalid,
                        format!("definition entity for '{service_name}' is invalid: {error}"),
                    )
                })?;
            let Some(current) = definition.scopes.descriptor(scope) else {
                return Err(Error::new(
                    FailureCode::ConfigConflict,
                    format!("Scope {scope:?} is not declared for service '{service_name}'"),
                ));
            };
            deleted_generation = current.generation;
            if let Some(expected) = expected_generation {
                if current.generation != expected {
                    return Err(Error::new(
                        FailureCode::ConfigConflict,
                        format!(
                            "the {scope:?} binding of service '{service_name}' changed since the unbind was queued (generation {expected} -> {}); the stale request was refused",
                            current.generation
                        ),
                    ));
                }
            }
            match scope {
                ScopeRef::Store => definition.scopes.store = None,
                ScopeRef::Agent { agent_id } => {
                    definition.scopes.agents.remove(agent_id);
                }
            }
            match store
                .kv()
                .compare_and_put_entity_revision(
                    "service_definitions",
                    service_name,
                    &revision,
                    serde_json::to_value(&definition).unwrap_or_default(),
                )
                .await
            {
                Ok(Some(_)) => {
                    committed = true;
                    break;
                }
                // Another definition write landed between our read and our
                // CAS: re-read, re-verify the generation, retry.
                Ok(None) => {}
                Err(KvError::Conflict(_)) => {}
                Err(error) => return Err(Error::from(error)),
            }
        }
        if !committed {
            return Err(Error::new(
                FailureCode::Internal,
                format!(
                    "definition for '{service_name}' stayed contended; the unbind retries with backoff"
                ),
            ));
        }
        // Durable witness, written at the only moment the deleted generation
        // is known exactly: this commit verified the descriptor inside the
        // CAS above, so the debt names what was ACTUALLY deleted — never a
        // counter value a concurrent declare has already advanced past it.
        // The seed strips generations at or below the debt and consumes
        // records it cannot act on, so a successor that re-declares above it
        // is untouched and a fully-synced removal is consumed on the next
        // seed. Insert-only: the record for one committed removal stands.
        let scope_tag = match scope {
            ScopeRef::Store => "store".to_string(),
            ScopeRef::Agent { agent_id } => format!("agent:{agent_id}"),
        };
        let debt_key = format!("{service_name}:{scope_tag}:{deleted_generation}:sync-debt");
        let debt = serde_json::json!({
            "committed_sync": {
                "service_name": service_name,
                "scope": serde_json::to_value(scope).unwrap_or_default(),
                "deleted_generation": deleted_generation,
                "at_unix_ms": chrono::Utc::now().timestamp_millis(),
            },
        });
        if let Err(error) = store
            .kv()
            .compare_and_put_entity(SERVICE_SYNC_DEBTS, &debt_key, None, debt)
            .await
        {
            tracing::warn!("[STORE] service sync debt {debt_key} could not be recorded: {error}");
        }
        Ok(deleted_generation)
    }

    /// The re-entrant post-commit half of an unbind: the generation fence,
    /// the scoped file delete, the projection CAS and the instance teardown.
    /// Idempotent, and safe to run long after the commit it belongs to: the
    /// fence re-proves this holder still owns the deleted generation's world,
    /// and the file write touches only entries still holding exactly that
    /// generation. Runs both for a fresh commit and for the committed-pending
    /// resume of an event whose sync failed or whose holder died.
    pub(crate) async fn sync_removed_service_scope(
        &self,
        store: &MCPStore,
        service_name: &str,
        scope: &ScopeRef,
        deleted_generation: u64,
    ) -> Result<()> {
        match self
            .sync_removed_service_scope_inner(store, service_name, scope, deleted_generation)
            .await
        {
            Ok(()) => Ok(()),
            Err(error) => Err(Error::new(
                FailureCode::Internal,
                format!(
                    "the committed removal of the {scope:?} binding of service '{service_name}' is still owed its file and instance sync: {error}"
                ),
            )),
        }
    }

    async fn sync_removed_service_scope_inner(
        &self,
        store: &MCPStore,
        service_name: &str,
        scope: &ScopeRef,
        deleted_generation: u64,
    ) -> Result<()> {
        // Test seam: park after the definition commit, before any post-commit
        // write, so the takeover regressions can rebuild the binding inside
        // this window (rr4- namespaces only; compiled out of production).
        #[cfg(test)]
        if store.namespace().starts_with("rr4-")
            && !store.namespace().starts_with("rr4-r6-file-")
            && !store.namespace().starts_with("rr4-r6-instance-")
            && !store.namespace().starts_with("rr4-r6-sweep-")
            && !store.namespace().starts_with("rr4-r6-postgate-")
        {
            crate::kv::entity::event_faults::park_after_definition_commit().await;
        }

        // The file write is scoped to what this commit deleted: the
        // conditional save re-reads the file under the same lock as every
        // other writer and removes the scope only while the file still holds
        // the exact deleted generation. A stale whole-config save would
        // otherwise clobber every concurrent change that landed since the
        // snapshot — a successor's rebuild or an unrelated service added in
        // the meantime. Ownership of everything after this write is proved
        // fresh by the cleanup gate below, so this write needs no separate
        // pre-check: the generation condition travels with the write.
        if store.kernel.runtime.sync_config_file {
            #[cfg(test)]
            if store.namespace().starts_with("rr4-r6-file-") {
                crate::kv::entity::event_faults::park_after_definition_commit().await;
            }
            store
                .kernel
                .control
                .config_manager
                .save_scope_removal_if_generation_matches(
                    service_name,
                    scope,
                    deleted_generation,
                )?;
        }

        let instance_id =
            ServiceInstanceKey::new(service_name.to_string(), scope.clone()).instance_id();

        // Cleanup gate, re-read fresh AFTER the file section: the definition
        // is the authority every declare/patch/reseed writes through, so it
        // is read again once the file work is done. A binding rebuilt at a
        // different generation while this holder synced the file stops the
        // teardown right at the gate; absent (or still exactly the deleted
        // generation — a stale echo nobody re-published, e.g. an aborted
        // allocation whose counter moved but whose durable writes never
        // landed) keeps this holder in charge of the deleted world.
        let (server, definition_revision) = match store
            .kv()
            .get_entity_with_revision("service_definitions", service_name)
            .await?
        {
            Some((entity, revision)) => {
                let definition: ServiceDefinitionEntity =
                    serde_json::from_value(entity).map_err(|error| {
                        Error::new(
                            FailureCode::ConfigInvalid,
                            format!("definition entity for '{service_name}' is invalid: {error}"),
                        )
                    })?;
                if let Some(current) = definition.scopes.descriptor(scope) {
                    if current.generation != deleted_generation {
                        // A successor re-declared the binding while this
                        // holder cleaned the file: every remaining write
                        // below belongs to the successor's world.
                        return Ok(());
                    }
                }
                let server =
                    MCPStore::server_config_from_definition(&ServiceDefinition::from(definition))?;
                (server, revision)
            }
            // The service was removed wholesale by a later writer; that
            // writer already projected the removal and tore down instances.
            None => return Ok(()),
        };
        // Serial ownership domain (the declare side takes the same mutex): from
        // here through the sweep the binding's other writer is excluded, so the
        // proof captured below cannot be interleaved away by a concurrent
        // re-declare.
        let binding_lock = self.binding_scope_lock(service_name, scope);
        let _binding_section = binding_lock.lock().await;
        // The instance entity revision is captured BEFORE the projection
        // CAS so a successor that re-declares and re-projects the same
        // stable instance id flips it: the delete below then refuses and
        // the live teardown is skipped — the successor keeps its world.
        let instance_revision = store
            .kv()
            .get_entity_with_revision("service_instances", &instance_id.to_string())
            .await?
            .map(|(_, revision)| revision);
        let landed = store
            .sync_definition_projection_if_unchanged(
                service_name,
                &server,
                chrono::Utc::now().timestamp(),
                &definition_revision,
            )
            .await?;
        if landed {
            // Test seam: park after the projection CAS landed, before the
            // conditional instance delete, so the regressions can re-declare
            // the binding inside this window (rr4- namespaces only).
            #[cfg(test)]
            if store.namespace().starts_with("rr4-r6-instance-") {
                crate::kv::entity::event_faults::park_after_definition_commit().await;
            }
            let instance_ours = match instance_revision {
                Some(revision) => store
                    .kv()
                    .compare_and_delete_entity_revision(
                        "service_instances",
                        &instance_id.to_string(),
                        &revision,
                    )
                    .await?,
                // Absent at gate time: nothing durable to delete, the world
                // is this holder's.
                None => true,
            };
            if instance_ours {
                // Test seam: park after the conditional delete landed, before
                // the final sweep, so the regressions can re-declare the
                // binding inside this window too (rr4- namespaces only).
                #[cfg(test)]
                if store.namespace().starts_with("rr4-r6-sweep-") {
                    crate::kv::entity::event_faults::park_after_definition_commit().await;
                }
                // Final-sweep ownership proof: our conditional delete just
                // landed, so the instance entity is absent unless a successor
                // re-projected it in the window since — and a successor's
                // world (live registration, tool entities, state, relations)
                // is not ours to tear down.
                let successor_reprojected = store
                    .kv()
                    .get_entity("service_instances", &instance_id.to_string())
                    .await?
                    .is_some();
                if !successor_reprojected {
                    // Test seam: park after the sweep gate passed, before the
                    // live teardown, so the regression can prove the serial
                    // binding domain holds the whole sweep: a re-declare
                    // started here stays parked on the binding mutex until
                    // this section releases (rr4- namespaces only).
                    #[cfg(test)]
                    if store.namespace().starts_with("rr4-r6-postgate-") {
                        crate::kv::entity::event_faults::park_after_definition_commit().await;
                    }
                    store.kernel.execution.pool.remove(instance_id).await.ok();
                    store
                        .kernel
                        .runtime
                        .applied_openapi_configs
                        .write()
                        .await
                        .remove(&instance_id);
                    store
                        .kernel
                        .control
                        .registry
                        .unregister_instance(instance_id)
                        .await;
                    store.kernel.control.auth.remove_status(instance_id).await;
                    store.remove_instance_projection(instance_id).await?;
                }
            }
        }
        Ok(())
    }
}
