//! Audit-ordered publication coordinator (issue #302 fix #1/#2).
//!
//! The cross-cutting invariant: **a mined record must never become
//! query-visible (published to the data store) before its template's audit
//! event is durable in the audit stream** (`AGENTS.md` §3.3, strengthened to
//! hold under concurrency and the inline size trigger).
//!
//! The miner emits a line's template audit event *and* its record within one
//! `MinerCluster::ingest` call (audit event first), under the pipeline's miner
//! lock. This coordinator owns clones of both sinks and enforces the invariant
//! on the cadence path via **snapshot-then-ordered-write**:
//!
//! 1. [`PublishCoordinator::drain_aged`] takes both buffers into owned batches —
//!    a cheap memory move, **no I/O**. The caller runs it under the pipeline's
//!    miner lock (`with_miner`), so the drain is atomic w.r.t. `ingest`: every
//!    record in the drained record batch has its template event in the drained
//!    audit batch (or already durable from a prior cadence) — no record/audit
//!    pair can be split across the drain (closes the TOCTOU race, issue #302 #1).
//! 2. [`PublishCoordinator::write_ordered`] runs **off the lock**: it writes the
//!    audit batch to durability *first*, and publishes the record batch to the
//!    data store **only after** the audit write succeeds. A transient audit
//!    failure holds the records (requeued, retried next cadence); a permanent
//!    audit failure drops the audit batch and still publishes the records — the
//!    documented degraded case (those templates render retained/empty).
//!
//! Between those two steps the drained records exist only in memory — out of
//! the buffers, not yet durable — so the snapshot holds the record sink's
//! in-flight publish guard from drain to settled write (issue #578): a
//! rotation/shutdown `wal_high_water` stamp quiesces these publishes
//! (`SharedParquetSink::quiesce_publishes`) before it can claim their WAL
//! frames durably captured.
//!
//! Rotation / shutdown already drain audit-before-record under the miner lock
//! (the receiver's `flush_then_snapshot`), and the inline size/ceiling publish
//! is gated by the record sink's audit barrier (also under the miner lock), so
//! every publication path is audit-ordered.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use ourios_core::audit::AuditEvent;
use ourios_core::record::MinedRecord;
use ourios_core::tenant::TenantId;
use ourios_parquet::PartitionKey;

use crate::audit_sink::{SharedParquetAuditSink, Ticket};
use crate::cadence::Epoch;
use crate::publisher::{Feed, Publisher, Returns, StoredFiles};
use crate::record_sink::{SharedParquetSink, TakenPartitions};

/// An atomic snapshot of both sinks' buffers, taken under the miner lock and
/// written off-lock by [`PublishCoordinator::write_ordered`].
///
/// Carries the record sink's in-flight publish guard (issue #578): from the
/// drain until this snapshot drops — the write completed, the records
/// requeued, or an unwind — its records count as in flight, and every
/// `wal_high_water` stamping path waits them out
/// (`SharedParquetSink::quiesce_publishes`) before it stamps.
#[derive(Debug)]
pub struct Drained {
    audit: Vec<AuditEvent>,
    records: TakenPartitions,
    guard: crate::record_sink::PublishGuard,
    ticket: Ticket,
}

impl Drained {
    /// Whether the snapshot holds nothing to write (both buffers were empty).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.audit.is_empty() && self.records.is_empty()
    }

    /// The cut epoch this publish was registered under (RFC 0052 §3.1).
    #[must_use]
    pub fn epoch(&self) -> Epoch {
        self.guard.epoch()
    }

    /// The audit position the records depend on — carried by any
    /// `ready` partition the drain took (§3.1).
    #[must_use]
    pub fn audit_watermark(&self) -> u64 {
        self.records.audit_watermark()
    }

    /// The estimated bytes the snapshot holds — the barrier's
    /// coalescing bound (§3.1).
    #[must_use]
    pub fn estimated_bytes(&self) -> usize {
        self.records.estimated_bytes()
    }

    /// The record partitions, borrowed.
    #[must_use]
    pub fn partitions(&self) -> &[(PartitionKey, Vec<MinedRecord>)] {
        self.records.partitions()
    }
}

/// What a drain does about an earlier take whose events are not durable
/// yet.
#[derive(Clone, Copy)]
enum Turn {
    Wait,
    Refuse,
}

/// Coordinates audit-ordered publication across the record + audit sinks
/// (issue #302). Cloneable: every clone drives the same two sinks.
#[derive(Clone)]
pub struct PublishCoordinator {
    record: SharedParquetSink,
    audit: SharedParquetAuditSink,
    /// Orders every take out of the two buffers against every park, and
    /// every audit-failure requeue, back into them (RFC 0052 §3.1). Both
    /// run outside the ingest exclusion, so without it a drain could land
    /// between their two requeues — splitting records from their audit
    /// events — or, in the rotation hook, between the drain and the cut's
    /// epoch, where the return would be dated at that cut and refuse
    /// nothing.
    ///
    /// Taken after the ingest exclusion and the miner lock, before the
    /// sinks' own locks, and never held while waiting on anything else.
    handoff: Arc<Mutex<()>>,
    /// Publishes a batch and feeds the RFC 0047 §3.3 graph from it — the
    /// one derivation site this coordinator's writes and its publisher
    /// share.
    feed: Feed,
    /// RFC 0052 §3.1's publisher thread, which writes what the encode
    /// pool detaches — through the same feed.
    publisher: Publisher,
}

impl PublishCoordinator {
    /// Count a cadence sweep step that panicked (#791) — see
    /// [`SharedParquetSink::record_cadence_panic`].
    pub fn record_cadence_panic(&self) {
        self.record.record_cadence_panic();
    }

    /// Build a coordinator over the two shared sinks.
    #[must_use]
    pub fn new(record: SharedParquetSink, audit: SharedParquetAuditSink) -> Self {
        record.hold_from(audit.held());
        let handoff = Arc::new(Mutex::new(()));
        let feed = Feed::new(Returns::new(record.clone(), Arc::clone(&handoff)));
        Self {
            record,
            audit,
            handoff,
            publisher: Publisher::new(feed.clone()),
            feed,
        }
    }

    /// Feed the RFC 0047 §3.3 graph from every batch this coordinator
    /// publishes — its ordered writes and everything its publisher writes
    /// for the encode pool: tuples are derived from the records about to
    /// be written and sent — asynchronously, best-effort, idempotent —
    /// once the batch is durable. The compaction sweep re-derives the
    /// same tuples later, so a failed send here only delays visibility.
    ///
    /// Attach before the coordinator is cloned or its publisher handed
    /// out: the publisher is rebuilt here, and a handle taken earlier
    /// keeps the feed it was built with.
    #[cfg(feature = "openfga")]
    #[must_use]
    pub fn with_graph_emitter(
        mut self,
        emitter: std::sync::Arc<crate::graph_emitter::GraphEmitter>,
    ) -> Self {
        self.feed = self.feed.with_graph_emitter(emitter);
        self.publisher = Publisher::new(self.feed.clone());
        self
    }

    /// Tell `stored` of every file this coordinator's feed stores, with the
    /// key it was written to and exactly its records, once its put
    /// succeeded; a quarantined record is in none.
    ///
    /// Attach before the coordinator is cloned or its publisher handed
    /// out, as `with_graph_emitter` is.
    #[must_use]
    pub fn with_stored_files(mut self, stored: StoredFiles) -> Self {
        self.feed = self.feed.with_stored_files(stored);
        self.publisher = Publisher::new(self.feed.clone());
        self
    }

    /// The feed this coordinator writes through.
    #[cfg(test)]
    pub(crate) fn feed(&self) -> &Feed {
        &self.feed
    }

    /// Buffer `record`, publishing through the feed whatever the ceiling
    /// and size triggers take for it, so those rows reach the RFC 0047
    /// §3.3 graph as a drained flush's do. The triggers take nothing until
    /// the audit barrier has made every event emitted so far durable.
    pub fn emit_published(&self, record: MinedRecord) {
        for (trigger, taken) in self.record.detach_concurrent(record) {
            if !taken.is_empty() {
                let registered = self.record.epochs().current();
                let _ = self
                    .feed
                    .publish(taken.into_partitions(), trigger, registered);
            }
        }
    }

    /// The publisher the encode pool hands its detached partitions to
    /// (RFC 0052 §3.1), writing through this coordinator's feed.
    #[must_use]
    pub fn publisher(&self) -> &Publisher {
        &self.publisher
    }

    /// Atomically take the audit buffer + the aged record partitions (the
    /// cadence drain). **Must be called under the pipeline's miner lock** so the
    /// drain is atomic w.r.t. `ingest`; it does only cheap memory moves, never
    /// I/O, so the lock is held for microseconds.
    ///
    /// The miner lock is also what makes the returned snapshot's in-flight
    /// guard sound (issue #578): the guard is acquired *before* the take,
    /// under the same lock every `wal_high_water` stamping path holds, so a
    /// concurrent rotation/shutdown either sees these records still buffered
    /// or sees them counted in flight — never neither.
    #[must_use]
    pub fn drain_aged(&self) -> Drained {
        let _handoff = self.lock_handoff();
        let guard = self.record.begin_publish();
        let (audit, ticket) = self.audit.take_ticketed();
        let records = self.record.drain_aged();
        Drained {
            audit,
            records,
            guard,
            ticket,
        }
    }

    /// Atomically take the audit buffer + **all** record partitions (rotation /
    /// shutdown). Same atomicity + in-flight-guard contract as
    /// [`Self::drain_aged`].
    #[must_use]
    pub fn drain_all(&self) -> Drained {
        let _handoff = self.lock_handoff();
        self.take_all()
    }

    /// [`Self::drain_all`], then `then` — with no park able to land
    /// between the two. The rotation hook opens its cut's epoch in
    /// `then`, so a park is dated either before the drain (the cut
    /// carries its records) or after the epoch (its settlement refuses
    /// the cut).
    pub fn drain_all_then<R>(&self, then: impl FnOnce() -> R) -> (Drained, R) {
        let _handoff = self.lock_handoff();
        let drained = self.take_all();
        (drained, then())
    }

    fn take_all(&self) -> Drained {
        let guard = self.record.begin_publish();
        let (audit, ticket) = self.audit.take_ticketed();
        let records = self.record.drain_all();
        Drained {
            audit,
            records,
            guard,
            ticket,
        }
    }

    fn lock_handoff(&self) -> MutexGuard<'_, ()> {
        self.handoff.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// RFC 0052 §3.1's **park**: put a drained snapshot back where the
    /// next drain finds it — the records into the sink's buffers as
    /// `ready`, keeping the `audit_watermark` that makes them
    /// publishable, and the events ahead of whatever the audit sink
    /// buffered meanwhile.
    ///
    /// A park is a settlement with a date on it, exactly like a requeue:
    /// without that, parking would be the one way out of §3.1's
    /// predicate — a pre-cut guard could park its partition after a cut
    /// had already drained the buffers, settle successfully, and the
    /// barrier would checkpoint over records that exist only in buffers
    /// it no longer holds.
    ///
    /// Both requeues and the date are one step against every drain —
    /// see `handoff`.
    pub fn park(&self, drained: Drained) {
        let _handoff = self.lock_handoff();
        let watermark = drained.audit_watermark();
        let Drained {
            audit,
            records,
            guard,
            ticket,
        } = drained;
        let registered = guard.epoch();
        self.audit.requeue(audit);
        self.record
            .park_ready(records.into_partitions(), watermark, registered);
        drop(ticket);
        // Dropped last, and deliberately: a `quiesce_publishes` that saw
        // the count reach zero before the records were back would see
        // them in neither the buffers nor the store, and stamp across
        // them.
        drop(guard);
    }

    /// Write a `drained` snapshot to durability **off the lock**, audit-first:
    /// the audit batch is written before any record partition is published, so
    /// a record never reaches the store before its template event is durable.
    ///
    /// A transient audit failure (events retained for retry) holds the records —
    /// they are requeued, not published — and returns `false`. A permanent audit
    /// failure (malformed content dropped, [`crate::audit_sink`]) does not block:
    /// the records publish (degraded — those templates render retained/empty).
    /// Records whose events may sit in an earlier drain that is not durable
    /// are requeued the same way, after this drain's own events are written
    /// (see `audit_sink::Ledger`). Returns whether everything was published (no transient retention on
    /// either sink) — the caller's snapshot-gating signal (no-loss, §3.4).
    ///
    /// Consuming `drained` settles its in-flight publish guard on return
    /// (issue #578) — on the success path once the records are durable, on
    /// the transient-failure path once they are requeued into the buffers,
    /// and on an unwind — which is what releases a stamping path waiting in
    /// `SharedParquetSink::quiesce_publishes`.
    #[must_use]
    pub fn write_ordered(&self, drained: Drained, trigger: &'static str) -> bool {
        self.write(drained, trigger, Turn::Refuse)
    }

    /// [`Self::write_ordered`] for the barrier's own drains: records behind
    /// an earlier take whose events are still being written wait for that
    /// write instead of requeueing. Only the barrier task may wait — see
    /// `audit_sink::Ledger` for why nothing it waits on waits on it.
    #[must_use]
    pub fn write_ordered_in_turn(&self, drained: Drained, trigger: &'static str) -> bool {
        self.write(drained, trigger, Turn::Wait)
    }

    fn write(&self, drained: Drained, trigger: &'static str, turn: Turn) -> bool {
        let Drained {
            audit,
            records,
            guard,
            ticket,
        } = drained;
        let registered = guard.epoch();
        // The guard settles when this returns, whichever arm took it.
        let _guard = guard;
        let retained = self.audit.write_retaining(audit);
        let held = self.audit.held();
        let mut records = records.into_partitions();
        if held.any() {
            // RFC 0056 §3.2: a held tenant's records are neither published
            // nor requeued; the WAL keeps them for the restart.
            records.retain(|(key, _)| !held.is_held(&TenantId::new(key.tenant_id.clone())));
            self.record.purge_held();
        }
        if !retained.is_empty() {
            // The audit stream didn't fully reach durability (a transient store
            // error). Do NOT publish the records — their template events aren't
            // durable yet. Requeue both for the next cadence (the WAL is the
            // durability of record), as one step against every drain: see
            // `handoff`. The ticket drops after the events are back, which
            // holds every drain taken before the requeue: see `audit_sink::Ledger`.
            let _handoff = self.lock_handoff();
            self.audit.requeue(retained);
            self.record.requeue(records, registered);
            drop(ticket);
            return false;
        }
        let cleared = match turn {
            Turn::Wait => ticket.clear_in_turn(),
            Turn::Refuse => ticket.clear(),
        };
        if !cleared {
            tracing::debug!(
                name: ourios_semconv::EVENT_OURIOS_RECEIVER_PUBLISH_HELD,
                { { ourios_semconv::OURIOS_SINK_FLUSH_TRIGGER } = trigger },
                "publish held: an earlier drain's template events are not durable yet, so the \
                 records are requeued for the drain that carries both"
            );
            let _handoff = self.lock_handoff();
            self.record.requeue(records, registered);
            return false;
        }
        // RFC 0056 §3.4: the cut may stamp past a held tenant's frames;
        // its floor in the checkpoint is what replays them.
        self.feed.publish(records, trigger, registered)
    }

    /// The record sink handle (for the receiver's existing flush/snapshot paths).
    #[must_use]
    pub fn record(&self) -> &SharedParquetSink {
        &self.record
    }

    /// The audit sink handle.
    #[must_use]
    pub fn audit(&self) -> &SharedParquetAuditSink {
        &self.audit
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::time::{Duration, UNIX_EPOCH};

    use ourios_core::audit::{
        AuditEvent, AuditPayload, AuditSink, ParamType, TemplateChange, hash_triggering_line,
    };
    use ourios_core::record::{BodyKind, MinedRecord, Param, RecordSink};
    use ourios_core::tenant::TenantId;
    use ourios_parquet::Store;

    use super::PublishCoordinator;
    use crate::audit_sink::{BufferingAuditSink, SharedParquetAuditSink};
    use crate::record_sink::{FlushConfig, ParquetRecordSink, SharedParquetSink};

    fn never_age() -> FlushConfig {
        FlushConfig {
            target_bytes: usize::MAX,
            max_buffer_age: Duration::ZERO, // every partition is "aged" → drained
            ceiling_bytes: usize::MAX,
        }
    }

    fn mined(tenant: &str) -> MinedRecord {
        MinedRecord {
            tenant_id: TenantId::new(tenant),
            template_id: 1,
            template_version: 1,
            severity_number: 9,
            severity_text: None,
            scope_name: None,
            scope_version: None,
            scope_attributes: Vec::new(),
            resource_schema_url: None,
            scope_schema_url: None,
            time_unix_nano: 1_775_127_480_000_000_000,
            observed_time_unix_nano: None,
            attributes: Vec::new(),
            dropped_attributes_count: 0,
            resource_attributes: Vec::new(),
            trace_id: None,
            span_id: None,
            flags: 0,
            event_name: None,
            body_kind: BodyKind::String,
            params: vec![Param {
                type_tag: ParamType::Num,
                value: "1".to_string(),
            }],
            separators: vec![String::new(), String::new()],
            body: None,
            confidence: 1.0,
            lossy_flag: false,
            ingest_position: None,
        }
    }

    fn created_event(tenant: &str) -> AuditEvent {
        AuditEvent {
            tenant_id: TenantId::new(tenant),
            timestamp: UNIX_EPOCH + Duration::from_secs(1_775_127_480),
            payload: AuditPayload::Template {
                template_id: 1,
                triggering_line_hash: hash_triggering_line(b"user 1 logged in"),
                triggering_line_sample: Some("user 1 logged in".to_owned()),
                change: TemplateChange::Created {
                    new_template: "user <*> logged in".to_owned(),
                },
            },
        }
    }

    fn data_files(root: &Path) -> Vec<std::path::PathBuf> {
        let mut out = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.filter_map(Result::ok) {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.extension().is_some_and(|x| x == "parquet") {
                    out.push(path);
                }
            }
        }
        out
    }

    #[test]
    fn write_ordered_holds_records_when_audit_write_fails() {
        // The invariant under a transient audit-store failure: the record
        // partition is NOT published even though the record store is healthy,
        // because its template event could not reach durability.
        let tmp = tempfile::TempDir::new().expect("temp");
        let data_root = tmp.path().join("data");
        let audit_root = tmp.path().join("audit");
        std::fs::create_dir_all(&data_root).expect("data root");
        std::fs::create_dir_all(&audit_root).expect("audit root");

        let records = SharedParquetSink::new(ParquetRecordSink::new(
            Store::local(&data_root).expect("data store"),
            never_age(),
        ));
        let audit = SharedParquetAuditSink::new(BufferingAuditSink::new(
            Store::local(&audit_root).expect("audit store"),
            1024,
        ));
        let coord = PublishCoordinator::new(records.clone(), audit.clone());

        // Buffer one record + its template event.
        records.clone().emit(mined("checkout"));
        audit.clone().emit(created_event("checkout"));

        // Sabotage the AUDIT store so its write fails transiently; the data
        // store stays healthy.
        std::fs::remove_dir_all(&audit_root).expect("remove audit dir");
        std::fs::write(&audit_root, b"not a directory").expect("sabotage audit");

        // Drain atomically, then ordered write.
        let drained = coord.drain_aged();
        assert!(!drained.is_empty(), "the snapshot captured both buffers");
        let published = coord.write_ordered(drained, "age");

        assert!(!published, "a transient audit failure holds the records");
        assert!(
            data_files(&data_root).is_empty(),
            "NO record partition was published while the audit event isn't durable (issue #302)",
        );
        assert_eq!(
            records.buffered_records(),
            1,
            "the record is requeued (the WAL is the durability of record)",
        );
        assert_eq!(
            audit.buffered_events(),
            1,
            "the audit event is retained too"
        );
    }

    #[test]
    fn write_ordered_publishes_audit_then_records_when_healthy() {
        let tmp = tempfile::TempDir::new().expect("temp");
        let data_root = tmp.path().join("data");
        let audit_root = tmp.path().join("audit");
        std::fs::create_dir_all(&data_root).expect("data root");
        std::fs::create_dir_all(&audit_root).expect("audit root");

        let records = SharedParquetSink::new(ParquetRecordSink::new(
            Store::local(&data_root).expect("data store"),
            never_age(),
        ));
        let audit = SharedParquetAuditSink::new(BufferingAuditSink::new(
            Store::local(&audit_root).expect("audit store"),
            1024,
        ));
        let coord = PublishCoordinator::new(records.clone(), audit.clone());

        records.clone().emit(mined("checkout"));
        audit.clone().emit(created_event("checkout"));

        let published = coord.write_ordered(coord.drain_aged(), "age");

        assert!(published, "a healthy store publishes everything");
        assert_eq!(records.buffered_records(), 0, "records drained");
        assert_eq!(audit.buffered_events(), 0, "audit drained");
        assert!(
            !data_files(&data_root).is_empty(),
            "the record partition is published once its audit event is durable",
        );
    }

    /// A coordinator told of stored files hears of each one its ordered
    /// write stores, with the key the file was written to and exactly the
    /// records in it (RFC 0065 §6.7's published entry).
    #[test]
    fn stored_files_are_reported_with_their_key_and_records() {
        let tmp = tempfile::TempDir::new().expect("temp");
        let data_root = tmp.path().join("data");
        let audit_root = tmp.path().join("audit");
        std::fs::create_dir_all(&data_root).expect("data root");
        std::fs::create_dir_all(&audit_root).expect("audit root");
        let store = Store::local(&data_root).expect("data store");
        let records = SharedParquetSink::new(ParquetRecordSink::new(store.clone(), never_age()));
        let audit = SharedParquetAuditSink::new(BufferingAuditSink::new(
            Store::local(&audit_root).expect("audit store"),
            1024,
        ));
        let seen: std::sync::Arc<std::sync::Mutex<Vec<(String, usize)>>> =
            std::sync::Arc::default();
        let into = std::sync::Arc::clone(&seen);
        let coord = PublishCoordinator::new(records.clone(), audit.clone()).with_stored_files(
            std::sync::Arc::new(move |object: &str, stored: &[MinedRecord]| {
                into.lock()
                    .expect("seen")
                    .push((object.to_owned(), stored.len()));
            }),
        );

        records.clone().emit(mined("checkout"));
        records.clone().emit(mined("checkout"));
        audit.clone().emit(created_event("checkout"));
        assert!(coord.write_ordered(coord.drain_aged(), "age"));

        let seen = seen.lock().expect("seen").clone();
        let [(object, rows)] = seen.as_slice() else {
            panic!("one file stored, not {seen:?}");
        };
        assert_eq!(*rows, 2);
        assert!(
            store.get_blocking(object).is_ok(),
            "{object} is in the store"
        );
    }

    /// A stored-file observer that panics does not stop the write: every
    /// other partition is still published, and the write reports success,
    /// since the rows are durable whatever the observer did.
    #[test]
    fn a_panicking_observer_does_not_stop_the_write() {
        let tmp = tempfile::TempDir::new().expect("temp");
        let data_root = tmp.path().join("data");
        let audit_root = tmp.path().join("audit");
        std::fs::create_dir_all(&data_root).expect("data root");
        std::fs::create_dir_all(&audit_root).expect("audit root");
        let records = SharedParquetSink::new(ParquetRecordSink::new(
            Store::local(&data_root).expect("data store"),
            never_age(),
        ));
        let audit = SharedParquetAuditSink::new(BufferingAuditSink::new(
            Store::local(&audit_root).expect("audit store"),
            1024,
        ));
        let coord = PublishCoordinator::new(records.clone(), audit.clone()).with_stored_files(
            std::sync::Arc::new(|_: &str, _: &[MinedRecord]| panic!("observer defect")),
        );

        for tenant in ["acme", "globex"] {
            records.clone().emit(mined(tenant));
            audit.clone().emit(created_event(tenant));
        }
        let published = coord.write_ordered(coord.drain_aged(), "age");

        assert!(published, "both partitions are durable");
        assert_eq!(records.buffered_records(), 0, "nothing left behind");
        assert_eq!(data_files(&data_root).len(), 2, "both files written");
    }

    struct Stores {
        _tmp: tempfile::TempDir,
        data_root: std::path::PathBuf,
        audit_root: std::path::PathBuf,
        records: SharedParquetSink,
        audit: SharedParquetAuditSink,
        coord: PublishCoordinator,
    }

    impl Stores {
        /// Both sinks as the server wires them: the record sink's inline
        /// audit barrier is the audit sink's own.
        fn new(target_bytes: usize) -> Self {
            let tmp = tempfile::TempDir::new().expect("temp");
            let data_root = tmp.path().join("data");
            let audit_root = tmp.path().join("audit");
            std::fs::create_dir_all(&data_root).expect("data root");
            std::fs::create_dir_all(&audit_root).expect("audit root");
            let audit = SharedParquetAuditSink::new(BufferingAuditSink::new(
                Store::local(&audit_root).expect("audit store"),
                1024,
            ))
            .holding();
            let barrier_audit = audit.clone();
            let records = SharedParquetSink::new(
                ParquetRecordSink::new(
                    Store::local(&data_root).expect("data store"),
                    FlushConfig {
                        target_bytes,
                        ..never_age()
                    },
                )
                .with_audit_barrier(Box::new(move || barrier_audit.barrier())),
            );
            let coord = PublishCoordinator::new(records.clone(), audit.clone());
            Self {
                _tmp: tmp,
                data_root,
                audit_root,
                records,
                audit,
                coord,
            }
        }

        /// A line that creates the template, then a drain; a second line
        /// of the same template — no event of its own — then a second
        /// drain. The second drain's record depends on the first's event.
        fn two_drains(&self) -> (super::Drained, super::Drained) {
            self.records.clone().emit(mined("checkout"));
            self.audit.clone().emit(created_event("checkout"));
            let first = self.coord.drain_aged();
            self.records.clone().emit(mined("checkout"));
            let second = self.coord.drain_aged();
            (first, second)
        }

        fn break_audit_store(&self) {
            std::fs::remove_dir_all(&self.audit_root).expect("remove audit dir");
            std::fs::write(&self.audit_root, b"not a directory").expect("sabotage audit");
        }

        fn mend_audit_store(&self) {
            std::fs::remove_file(&self.audit_root).expect("remove the sabotage");
            std::fs::create_dir_all(&self.audit_root).expect("audit root");
        }

        /// `drained`'s audit write fails, so its events go back to the
        /// buffer; the store is mended afterwards.
        fn fail_audit_write(&self, drained: super::Drained) {
            self.break_audit_store();
            assert!(!self.coord.write_ordered(drained, "age"));
            self.mend_audit_store();
        }

        /// `drained` is refused, and `buffered` records are held.
        fn assert_refused(&self, drained: super::Drained, trigger: &'static str, buffered: usize) {
            assert!(!self.coord.write_ordered(drained, trigger));
            self.assert_held(buffered);
        }

        /// No record is in the store, and `buffered` are held for a
        /// later drain.
        fn assert_held(&self, buffered: usize) {
            assert!(
                data_files(&self.data_root).is_empty(),
                "no record is published before its template event is durable",
            );
            assert_eq!(self.records.buffered_records(), buffered);
        }

        /// The next drain carries every held record with its event.
        fn assert_next_drain_publishes_everything(&self) {
            assert!(
                self.coord.write_ordered(self.coord.drain_aged(), "age"),
                "the next drain publishes",
            );
            assert_eq!(self.audit.buffered_events(), 0);
            assert_eq!(self.records.buffered_records(), 0);
        }
    }

    /// The age sweep and the barrier drain concurrently: a drain can hold
    /// a template's created event, unwritten, while a later drain holds a
    /// record of that template and nothing else.
    #[test]
    fn a_later_drain_does_not_publish_ahead_of_an_earlier_drains_unwritten_events() {
        let stores = Stores::new(usize::MAX);
        let (first, second) = stores.two_drains();
        stores.assert_refused(second, "age", 1);

        assert!(stores.coord.write_ordered(first, "barrier"));
        stores.assert_next_drain_publishes_everything();
    }

    /// The earlier drain's audit write fails and its events go back to
    /// the buffer — after the later drain was taken without them.
    #[test]
    fn a_later_drain_does_not_publish_over_an_earlier_drains_requeued_events() {
        let stores = Stores::new(usize::MAX);
        let (first, second) = stores.two_drains();
        stores.fail_audit_write(first);

        stores.assert_refused(second, "barrier", 2);
        stores.assert_next_drain_publishes_everything();
    }

    /// The size trigger's inline publish runs beside the drains — on an
    /// encode worker, off the miner lock — so its audit barrier must see
    /// events a drain holds, not only the ones still buffered.
    #[test]
    fn an_inline_publish_does_not_run_ahead_of_events_a_drain_holds() {
        let stores = Stores::new(1);
        stores.audit.clone().emit(created_event("checkout"));
        let held = stores.coord.drain_aged();

        stores.records.clone().emit(mined("checkout"));
        stores.assert_held(1);

        assert!(stores.coord.write_ordered(held, "age"));
        stores.assert_next_drain_publishes_everything();
    }

    /// An event RFC 0005 §3.7's writer refuses for good: a type expansion
    /// whose template changed (`TemplateMustNotChange`).
    fn unwritable_event(tenant: &str) -> AuditEvent {
        AuditEvent {
            payload: AuditPayload::Template {
                template_id: 1,
                triggering_line_hash: hash_triggering_line(b"user 1 logged in"),
                triggering_line_sample: None,
                change: TemplateChange::TypeExpanded {
                    old_version: 1,
                    new_version: 1,
                    old_template: "user <*> logged in".to_owned(),
                    new_template: "user <*> logged out".to_owned(),
                    slots_expanded: Vec::new(),
                },
            },
            ..created_event(tenant)
        }
    }

    /// An event whose timestamp derives no audit partition.
    fn pre_epoch_event(tenant: &str) -> AuditEvent {
        AuditEvent {
            timestamp: UNIX_EPOCH - Duration::from_secs(1),
            ..created_event(tenant)
        }
    }

    /// The data files published for `tenant`.
    fn tenant_files(root: &Path, tenant: &str) -> usize {
        let dir = format!("tenant_id={tenant}");
        data_files(root)
            .iter()
            .filter(|p| p.components().any(|c| c.as_os_str() == dir.as_str()))
            .count()
    }

    /// RFC0056.1 and .2: `acme`'s template event is permanently unwritable,
    /// `globex`'s writes; `globex` publishes, `acme` is held and its records
    /// are dropped, now and on later drains.
    /// `published` is what the hold's publish reports: whether a cut may
    /// stamp over it.
    fn holds_the_tenant(unwritable: AuditEvent, published: bool) {
        let stores = Stores::new(usize::MAX);
        let (acme, globex) = (TenantId::new("acme"), TenantId::new("globex"));
        stores.records.clone().emit(mined("acme"));
        stores.records.clone().emit(mined("globex"));
        stores.audit.clone().emit(unwritable);
        stores.audit.clone().emit(created_event("globex"));

        assert_eq!(
            stores.coord.write_ordered(stores.coord.drain_aged(), "age"),
            published,
            "what the hold's publish reports"
        );
        let held = stores.audit.held();
        assert!(
            held.is_held(&acme) && !held.is_held(&globex),
            "acme alone is held"
        );
        assert_published(&stores, (0, 1));
        assert_eq!(stores.audit.buffered_events(), 0);

        stores.records.clone().emit(mined("acme"));
        stores.records.clone().emit(mined("globex"));
        let _ = stores.coord.write_ordered(stores.coord.drain_aged(), "age");
        assert_published(&stores, (0, 2));
    }

    /// `acme` and `globex` have published `files` data files each, and no
    /// record is left buffered.
    fn assert_published(stores: &Stores, (acme, globex): (usize, usize)) {
        assert_eq!(
            tenant_files(&stores.data_root, "acme"),
            acme,
            "acme's files"
        );
        assert_eq!(
            tenant_files(&stores.data_root, "globex"),
            globex,
            "globex's files"
        );
        assert_eq!(
            stores.records.buffered_records(),
            0,
            "nothing left buffered"
        );
    }

    #[test]
    #[ignore = "superseded: with held floors (RFC 0056 §3.4) a hold no longer keeps the cut \
                from stamping; see rfc0056_1_a_permanent_audit_write_failure_holds_only_the_tenant"]
    fn rfc0056_1_a_permanent_audit_write_failure_holds_the_tenant() {
        holds_the_tenant(unwritable_event("acme"), false);
    }

    #[test]
    #[ignore = "superseded: with held floors (RFC 0056 §3.4) a hold no longer keeps the cut \
                from stamping; see rfc0056_2_a_derive_failure_holds_only_the_tenant"]
    fn rfc0056_2_a_derive_failure_takes_the_same_path() {
        holds_the_tenant(pre_epoch_event("acme"), false);
    }

    /// The publish succeeds for the rest: the held tenant's floor, not a
    /// refused stamp, is what replays its frames (RFC 0056 §3.4).
    #[test]
    fn rfc0056_1_a_permanent_audit_write_failure_holds_only_the_tenant() {
        holds_the_tenant(unwritable_event("acme"), true);
    }

    #[test]
    fn rfc0056_2_a_derive_failure_holds_only_the_tenant() {
        holds_the_tenant(pre_epoch_event("acme"), true);
    }

    /// `acme`'s template event that no write accepts, and `globex`'s that
    /// writes; the stores and the two tenants.
    fn held_acme(target_bytes: usize) -> (Stores, TenantId) {
        let stores = Stores::new(target_bytes);
        stores.audit.clone().emit(unwritable_event("acme"));
        stores.audit.clone().emit(created_event("globex"));
        (stores, TenantId::new("acme"))
    }

    /// RFC0056.1's inline arm: the size trigger's audit barrier is where
    /// the hold begins, so the record that fired it is dropped with its
    /// tenant, and `globex` flushes on its own size trigger as before.
    #[test]
    fn rfc0056_1_an_inline_size_flush_holds_the_tenant_and_spares_the_rest() {
        let (stores, acme) = held_acme(1);
        stores.records.clone().emit(mined("acme"));
        assert!(stores.audit.held().is_held(&acme), "the barrier held acme");
        stores.records.clone().emit(mined("globex"));

        assert_published(&stores, (0, 1));
        assert_eq!(
            stores.records.buffered_bytes(),
            0,
            "acme's bytes are released"
        );
    }

    /// RFC0056.1: an event of `acme` retained after a transient failure is
    /// dropped once a later write holds `acme`, so it never blocks others.
    #[test]
    fn rfc0056_1_a_held_tenants_retained_events_drop_with_the_hold() {
        let stores = Stores::new(usize::MAX);
        stores.records.clone().emit(mined("acme"));
        stores.audit.clone().emit(created_event("acme"));
        stores.fail_audit_write(stores.coord.drain_aged());
        assert_eq!(stores.audit.buffered_events(), 1, "retained for retry");

        stores.audit.clone().emit(unwritable_event("acme"));
        let _ = stores.coord.write_ordered(stores.coord.drain_aged(), "age");

        assert!(stores.audit.held().is_held(&TenantId::new("acme")));
        assert_eq!(
            stores.audit.buffered_events(),
            0,
            "the retained event is dropped"
        );
        assert_published(&stores, (0, 0));
    }

    /// RFC0056.1: once `acme` is held, no boundary takes its records: not
    /// the encode pool's detach, not a requeue, not an owned publish of a
    /// partition taken before the hold.
    #[test]
    fn rfc0056_1_no_boundary_takes_a_held_tenants_records() {
        let (stores, acme) = held_acme(usize::MAX);
        stores.records.clone().emit(mined("acme"));
        stores.records.clone().emit(mined("globex"));
        let _ = stores.coord.write_ordered(stores.coord.drain_aged(), "age");
        assert!(stores.audit.held().is_held(&acme));
        let key = ourios_parquet::PartitionKey::derive(&mined("acme")).expect("key");

        let [ceiling, size] = stores.records.detach_concurrent(mined("acme"));
        assert!(
            ceiling.1.is_empty() && size.1.is_empty(),
            "detach takes nothing"
        );
        stores.records.requeue(
            vec![(key.clone(), vec![mined("acme")])],
            crate::cadence::Epoch::LAST,
        );
        assert_eq!(
            stores.records.buffered_records(),
            0,
            "a requeue restores nothing"
        );
        assert!(
            stores.records.publish_owned(
                vec![(key, vec![mined("acme")])],
                "size",
                crate::cadence::Epoch::LAST
            ),
            "nothing is left to publish",
        );
        assert_eq!(tenant_files(&stores.data_root, "acme"), 0);
    }

    /// RFC0056.1: a held tenant's template event returned to the audit
    /// sink, as a refused drain's events are, is not restored, so it cannot
    /// block another tenant's barrier.
    #[test]
    fn rfc0056_1_a_requeued_event_of_a_held_tenant_is_not_restored() {
        let (stores, acme) = held_acme(usize::MAX);
        stores.records.clone().emit(mined("acme"));
        let _ = stores.coord.write_ordered(stores.coord.drain_aged(), "age");
        assert!(stores.audit.held().is_held(&acme));

        stores.audit.requeue(vec![created_event("acme")]);

        assert_eq!(stores.audit.buffered_events(), 0, "nothing restored");
    }

    /// An RFC 0026 denial event for `tenant`.
    fn denial_event(tenant: &str) -> AuditEvent {
        AuditEvent {
            payload: AuditPayload::IngestDenied {
                token_name: "ingest-a".to_owned(),
            },
            ..created_event(tenant)
        }
    }

    /// #1396: a hold drops only template events. A denied batch never
    /// reaches the WAL, so replay cannot regenerate its denial: the hold
    /// keeps a denial buffered before it, emitted after it, or requeued.
    #[test]
    fn rfc0056_1_a_hold_keeps_the_tenants_denial_events() {
        let stores = Stores::new(usize::MAX);
        stores.audit.clone().emit(unwritable_event("acme"));
        let holding = stores.coord.drain_aged();
        stores.audit.clone().emit(denial_event("acme"));

        let _ = stores.coord.write_ordered(holding, "age");
        assert!(stores.audit.held().is_held(&TenantId::new("acme")));
        assert_eq!(stores.audit.buffered_events(), 1, "kept through the purge");

        stores.audit.clone().emit(denial_event("acme"));
        stores.audit.requeue(vec![denial_event("acme")]);
        assert_eq!(
            stores.audit.buffered_events(),
            3,
            "emitted and requeued, kept"
        );
    }

    /// #1396: the denials a hold keeps reach the store — buffered before
    /// it, emitted after it and requeued — while the tenant stays held.
    #[test]
    fn rfc0056_1_a_held_tenants_denials_are_written() {
        let stores = Stores::new(usize::MAX);
        stores.audit.clone().emit(unwritable_event("acme"));
        let holding = stores.coord.drain_aged();
        stores.audit.clone().emit(denial_event("acme"));
        let _ = stores.coord.write_ordered(holding, "age");
        stores.audit.clone().emit(denial_event("acme"));
        stores.audit.requeue(vec![denial_event("acme")]);

        assert!(stores.audit.flush());
        assert!(stores.audit.held().is_held(&TenantId::new("acme")));
        let denials = data_files(&stores.audit_root)
            .iter()
            .flat_map(|path| {
                ourios_parquet::AuditReader::open_file(path)
                    .expect("open audit file")
                    .read_all()
                    .expect("read audit file")
            })
            .filter(|e| matches!(e.payload, AuditPayload::IngestDenied { .. }))
            .count();
        assert_eq!(denials, 3, "every kept denial is written");
    }

    /// #1396: a denial that is lost for good holds no tenant, since a hold
    /// exists to stop records publishing ahead of their template events.
    #[test]
    fn rfc0056_1_a_lost_denial_alone_holds_no_tenant() {
        let stores = Stores::new(usize::MAX);
        stores.audit.clone().emit(AuditEvent {
            timestamp: UNIX_EPOCH - Duration::from_secs(1),
            ..denial_event("acme")
        });

        let _ = stores.coord.write_ordered(stores.coord.drain_aged(), "age");

        assert!(!stores.audit.held().is_held(&TenantId::new("acme")));
    }
}
