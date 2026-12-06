//! One committed-data subscription per runtime, independent of proxy and mount lifetimes.
use super::MountReconciler;
use mcpstore::{InstanceId, RuntimePhase};
use openkeyv::ChangeSubscription;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tokio::sync::watch;
use tokio::time::{sleep, sleep_until, Duration, Instant};

pub(super) async fn run(
    mounts: Arc<MountReconciler>,
    (mut feed, mut generation): (ChangeSubscription, u64),
    mut membership: watch::Receiver<u64>,
) {
    let mut epoch = mounts.store.subscribe_event_epoch();
    let mut phases = HashMap::new();
    let mut states = HashSet::new();
    let mut refresh = false;
    let mut batch = None;
    loop {
        if *epoch.borrow_and_update() != generation {
            // An old feed can remain live after cutover. Subscribe first, then
            // reread everything to cover both the gap and queued changes.
        } else {
            tokio::select! {
                biased;
                _ = epoch.changed() => continue,
                _ = sleep_until(batch.unwrap_or_else(Instant::now)), if batch.is_some() => {
                    for id in states.drain() {
                        match mounts.store.service_state_entry(id).await {
                            Ok(state) => {
                                let visible = state.phase == RuntimePhase::Running;
                                refresh |= phases.insert(id, visible) != Some(visible);
                            }
                            Err(_) => { phases.remove(&id); refresh = true; }
                        }
                    }
                    if refresh {
                        // A dynamic mount may be between its first read and insertion.
                        let catalogs: Vec<_> = {
                            let _update = mounts.update.lock().await;
                            mounts.mounts.read().unwrap().values().map(|m| m.catalog.clone()).collect()
                        };
                        for catalog in catalogs {
                            catalog.refresh_projection().await;
                        }
                    }
                    refresh = false;
                    batch = None;
                    continue;
                }
                result = membership.changed() => {
                    if result.is_err() { return; }
                    refresh = true;
                }
                result = feed.recv() => match result {
                    Ok(Some(change)) => {
                        if change.collection.ends_with(":service_state") {
                            if let Some(id) = change.key.split_once('@').and_then(|(id, _)| id.parse::<InstanceId>().ok()) {
                                states.insert(id);
                            } else { refresh = true; }
                        } else { refresh = true; }
                    }
                    result => {
                        tracing::warn!(?result, "gateway tool projection feed interrupted");
                        resubscribe(&mounts, &mut feed, &mut generation).await;
                        phases.clear();
                        refresh = true;
                    }
                }
            }
            batch.get_or_insert_with(|| Instant::now() + Duration::from_millis(40));
            continue;
        }
        resubscribe(&mounts, &mut feed, &mut generation).await;
        phases.clear();
        refresh = true;
        batch = Some(Instant::now());
    }
}

async fn resubscribe(
    mounts: &MountReconciler,
    feed: &mut ChangeSubscription,
    generation: &mut u64,
) {
    let mut delay = Duration::from_millis(100);
    loop {
        match mounts.store.subscribe_tool_projection_changes().await {
            Ok(fresh) => {
                (*feed, *generation) = fresh;
                return;
            }
            Err(error) => tracing::warn!(%error, "gateway tool projection resubscribe failed"),
        }
        sleep(delay).await;
        delay = (delay * 2).min(Duration::from_secs(5));
    }
}
