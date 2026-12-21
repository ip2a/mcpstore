use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use mcpstore::config::GatewayCallsConfig;
use rusqlite::Connection;

use super::GatewayCallRecord;

enum HistoryItem {
    Save(GatewayCallRecord),
    // Drained only by the test-only flush() below; production matches it in
    // the writer loop, so the arm must stay compilable in non-test builds.
    #[cfg_attr(not(test), allow(dead_code))]
    Flush(std::sync::mpsc::Sender<()>),
}

/// Durable latest-state gateway call stories in the existing telemetry DB.
pub(super) struct GatewayCallHistory {
    tx: Option<std::sync::mpsc::Sender<HistoryItem>>,
}

impl GatewayCallHistory {
    pub(super) fn open(
        path: &Path,
        config: &GatewayCallsConfig,
    ) -> rusqlite::Result<(Arc<Self>, Vec<GatewayCallRecord>)> {
        let conn = Connection::open(path)?;
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS gateway_calls (
                call_id TEXT PRIMARY KEY,
                seq INTEGER NOT NULL,
                updated_at_unix_ms INTEGER NOT NULL,
                record_json TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_gateway_calls_seq ON gateway_calls(seq);",
        )?;
        purge_expired(&conn, config)?;
        let mut stmt =
            conn.prepare("SELECT record_json FROM gateway_calls ORDER BY seq DESC LIMIT ?1")?;
        let memory_capacity = i64::try_from(config.memory_capacity).unwrap_or(i64::MAX);
        let saved = stmt
            .query_map([memory_capacity], |row| row.get::<_, String>(0))?
            .map(|row| {
                let json = row?;
                serde_json::from_str(&json).map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        0,
                        rusqlite::types::Type::Text,
                        Box::new(error),
                    )
                })
            })
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(stmt);
        drop(conn);

        // Reads and startup cleanup remain available when new persistence is off.
        let tx = if config.enabled && config.persist {
            // Snapshot updates may briefly outpace SQLite; coalesce this queue if
            // sustained writer lag becomes measurable rather than dropping terminals.
            let (tx, rx) = std::sync::mpsc::channel::<HistoryItem>();
            let writer_path = path.to_path_buf();
            let writer_config = config.clone();
            std::thread::Builder::new()
                .name("gateway-call-writer".to_string())
                .spawn(move || {
                    let Ok(conn) = Connection::open(writer_path) else {
                        tracing::error!("gateway call writer could not reopen telemetry DB");
                        return;
                    };
                    if let Err(error) = conn.busy_timeout(Duration::from_secs(5)) {
                        tracing::error!(%error, "gateway call writer could not configure SQLite");
                        return;
                    }
                    let mut last_purge = std::time::Instant::now();
                    loop {
                        match rx.recv_timeout(Duration::from_millis(100)) {
                            Ok(HistoryItem::Flush(done)) => {
                                let _ = done.send(());
                            }
                            Ok(HistoryItem::Save(record)) => {
                                let result = serde_json::to_string(&record)
                                    .map_err(|error| error.to_string());
                                match result {
                                    Ok(json) => {
                                        if let Err(error) = conn.execute(
                                            "INSERT INTO gateway_calls
                                                (call_id, seq, updated_at_unix_ms, record_json)
                                             VALUES (?1, ?2, ?3, ?4)
                                             ON CONFLICT(call_id) DO UPDATE SET
                                                seq = excluded.seq,
                                                updated_at_unix_ms = excluded.updated_at_unix_ms,
                                                record_json = excluded.record_json",
                                            rusqlite::params![
                                                record.call_id,
                                                record.seq,
                                                now_ms(),
                                                json
                                            ],
                                        ) {
                                            tracing::warn!(%error, "gateway call snapshot insert failed");
                                        }
                                    }
                                    Err(error) => {
                                        tracing::warn!(%error, "gateway call snapshot encoding failed")
                                    }
                                }
                            }
                            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                                if last_purge.elapsed() >= Duration::from_secs(3600) {
                                    if let Err(error) = purge_expired(&conn, &writer_config) {
                                        tracing::warn!(%error, "gateway call retention purge failed");
                                    }
                                    last_purge = std::time::Instant::now();
                                }
                            }
                            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                        }
                    }
                })
                .expect("spawn gateway call writer");
            Some(tx)
        } else {
            None
        };
        Ok((Arc::new(Self { tx }), saved))
    }

    pub(super) fn save(&self, record: GatewayCallRecord) {
        if let Some(tx) = &self.tx {
            if let Err(error) = tx.send(HistoryItem::Save(record)) {
                tracing::warn!(%error, "gateway call snapshot queue is unavailable");
            }
        }
    }

    #[cfg(test)]
    pub(super) fn flush(&self) {
        if let Some(tx) = &self.tx {
            let (done, wait) = std::sync::mpsc::channel();
            tx.send(HistoryItem::Flush(done)).unwrap();
            wait.recv().unwrap();
        }
    }
}

/// Read-only view of the durable call log, used by the app plane while the
/// gateway child is stopped so the panel keeps showing the last known calls.
///
/// Unlike [`GatewayCallHistory::open`] this never spawns the writer thread,
/// purges expired rows, or repairs interrupted calls: the child owns those
/// responsibilities on boot, and a read-only caller must not rewrite history
/// it is only trying to display.
pub(super) fn load_saved(
    path: &Path,
    config: &GatewayCallsConfig,
) -> rusqlite::Result<(u64, Vec<GatewayCallRecord>)> {
    // Read-only connection so a stopped gateway can never contend with the
    // writer thread of a concurrently running one.
    let conn = rusqlite::Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    conn.busy_timeout(Duration::from_secs(5))?;
    let exists: Option<String> = conn
        .query_row(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'gateway_calls'",
            [],
            |row| row.get(0),
        )
        .ok();
    if exists.is_none() {
        return Ok((0, Vec::new()));
    }
    let limit = i64::try_from(config.memory_capacity).unwrap_or(i64::MAX);
    let mut stmt = conn.prepare(
        "SELECT seq, record_json FROM gateway_calls ORDER BY seq DESC LIMIT ?1",
    )?;
    let rows = stmt
        .query_map([limit], |row| {
            let json: String = row.get(1)?;
            serde_json::from_str::<GatewayCallRecord>(&json).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    1,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let latest = rows.first().map_or(0, |record| record.seq);
    let mut saved = rows;
    saved.sort_by_key(|record| record.seq);
    Ok((latest, saved))
}

fn purge_expired(conn: &Connection, config: &GatewayCallsConfig) -> rusqlite::Result<()> {
    if let Some(days) = config.retention_days {
        let age = i64::try_from(days)
            .unwrap_or(i64::MAX)
            .saturating_mul(24 * 3600 * 1000);
        conn.execute(
            "DELETE FROM gateway_calls WHERE updated_at_unix_ms < ?1",
            [now_ms().saturating_sub(age)],
        )?;
    }
    if let Some(limit) = config.max_calls {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        conn.execute(
            "DELETE FROM gateway_calls WHERE call_id NOT IN \
             (SELECT call_id FROM gateway_calls ORDER BY seq DESC LIMIT ?1)",
            [limit],
        )?;
    }
    Ok(())
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::{GatewayCallKind, GatewayCallPhase};
    use mcpstore::{ScopeRef, ServiceInstanceKey};

    fn record() -> GatewayCallRecord {
        GatewayCallRecord {
            error_code: None,
            seq: 1,
            call_id: "persistent-call".to_string(),
            phase: GatewayCallPhase::CallingUpstream,
            upstream_name: Some("echo".to_string()),
            namespace_applied: false,
            name_mapped: false,
            error: None,
            routing_ms: Some(1),
            request_write_ms: None,
            first_byte_ms: None,
            response_read_ms: None,
            at_unix_ms: now_ms() as u64,
            caller: Some("test".to_string()),
            kind: GatewayCallKind::Tool,
            name: "demo__echo".to_string(),
            instance_id: Some(ServiceInstanceKey::new("demo", ScopeRef::Store).instance_id()),
            service_name: "demo".to_string(),
            duration_ms: 0,
            success: false,
        }
    }

    #[test]
    fn snapshots_upsert_and_restore_latest_state() {
        let path = std::env::temp_dir().join(format!(
            "mcpstore-gateway-history-{}-{}.db",
            std::process::id(),
            now_ms()
        ));
        let mut saved = record();
        let config = GatewayCallsConfig::default();
        {
            let (history, restored) = GatewayCallHistory::open(&path, &config).unwrap();
            assert!(restored.is_empty());
            history.save(saved.clone());
            saved.seq = 2;
            saved.phase = GatewayCallPhase::Succeeded;
            saved.success = true;
            saved.duration_ms = 5;
            history.save(saved.clone());
            history.flush();
        }
        let (_, restored) = GatewayCallHistory::open(&path, &config).unwrap();
        assert_eq!(restored, vec![saved]);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn disabled_persistence_still_reads_and_applies_retention() {
        let path = std::env::temp_dir().join(format!(
            "mcpstore-gateway-history-disabled-{}-{}.db",
            std::process::id(),
            now_ms()
        ));
        let mut old = record();
        old.call_id = "old-call".to_string();
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE gateway_calls (
                call_id TEXT PRIMARY KEY,
                seq INTEGER NOT NULL,
                updated_at_unix_ms INTEGER NOT NULL,
                record_json TEXT NOT NULL
            );",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO gateway_calls (call_id, seq, updated_at_unix_ms, record_json)
             VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![
                old.call_id,
                old.seq,
                now_ms() - 31 * 24 * 3600 * 1000,
                serde_json::to_string(&old).unwrap()
            ],
        )
        .unwrap();
        old.call_id = "new-call".to_string();
        old.seq = 2;
        conn.execute(
            "INSERT INTO gateway_calls (call_id, seq, updated_at_unix_ms, record_json)
             VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![
                old.call_id,
                old.seq,
                now_ms(),
                serde_json::to_string(&old).unwrap()
            ],
        )
        .unwrap();
        drop(conn);

        let mut config = GatewayCallsConfig::default();
        config.enabled = false;
        config.persist = false;
        config.max_calls = Some(1);
        let (history, restored) = GatewayCallHistory::open(&path, &config).unwrap();
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].call_id, "new-call");
        history.save(record());
        history.flush();
        drop(history);
        let (_, restored) = GatewayCallHistory::open(&path, &config).unwrap();
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].call_id, "new-call");
        std::fs::remove_file(path).ok();
    }

    /// The raw durable-log read must surface the persisted rows without
    /// rewriting them: no repair of interrupted calls, no retention purge.
    /// Presentation-level adjustment of an interrupted call belongs to
    /// `GatewayCallLog::load_persisted`, one layer up.
    #[test]
    fn read_only_load_restores_records_without_rewriting_them() {
        let path = std::env::temp_dir().join(format!(
            "mcpstore-gateway-history-readonly-{}-{}.db",
            std::process::id(),
            now_ms()
        ));
        let config = GatewayCallsConfig::default();
        let first = record();
        let mut second = record();
        second.call_id = "second-call".to_string();
        second.seq = 2;
        {
            let (history, _) = GatewayCallHistory::open(&path, &config).unwrap();
            history.save(first);
            history.save(second);
            history.flush();
        }

        // The raw rows keep the interrupted phase; load_persisted adjusts it.
        let (latest, restored) = load_saved(&path, &config).unwrap();
        assert_eq!(latest, 2);
        assert_eq!(restored.len(), 2);
        assert_eq!(restored[0].seq, 1);
        assert_eq!(restored[1].call_id, "second-call");
        assert!(matches!(
            restored[0].phase,
            GatewayCallPhase::CallingUpstream
        ));

        // Nothing was rewritten by the read.
        let conn = Connection::open(&path).unwrap();
        let untouched: i64 = conn
            .query_row(
                "SELECT updated_at_unix_ms FROM gateway_calls WHERE call_id = 'persistent-call'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(untouched > 0);
        drop(conn);

        std::fs::remove_file(path).ok();
    }

    /// A DB that never saw the gateway must read as empty rather than error.
    #[test]
    fn read_only_load_tolerates_a_missing_call_table() {
        let path = std::env::temp_dir().join(format!(
            "mcpstore-gateway-history-no-table-{}-{}.db",
            std::process::id(),
            now_ms()
        ));
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch("CREATE TABLE unrelated (id INTEGER PRIMARY KEY);")
                .unwrap();
        }
        let config = GatewayCallsConfig::default();
        let (latest, restored) = load_saved(&path, &config).unwrap();
        assert_eq!(latest, 0);
        assert!(restored.is_empty());
        std::fs::remove_file(path).ok();
    }
}
