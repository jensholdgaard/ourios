//! Publication from a group's flusher (RFC 0065 §6.5, §6.7): the rows a
//! tail replica mined, each stamped with its ingest position in the
//! group's log (§6.6), and the audit events its miner emitted for them,
//! handed to the same publish path the local receiver uses after the ack.
//!
//! Audit events are handed over before the rows of the same step, and the
//! [`PublishCoordinator`] writes every drained event durably before any
//! file holding rows drained with it, so a template's events reach the
//! store before the first file whose rows use it. A handoff and a drain's
//! capture exclude each other, as the local path's miner lock makes them.
//! The record sink's size trigger publishes inline, once the audit sink's
//! barrier has made every event emitted so far durable; the age trigger
//! and a full flush are the caller's to drive, and flushes run one at a
//! time.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::Notify;

use ourios_core::audit::{AuditEvent, AuditSink as _};
use ourios_core::record::{IngestPosition, MinedRecord};
use ourios_core::sync::lock_recover;

use super::kept::{Erasures, Kept};
use super::mining::MinedRow;
use crate::audit_sink::SharedParquetAuditSink;
use crate::publish::PublishCoordinator;
use crate::record_sink::{ParquetRecordSink, SharedParquetSink};

/// A flusher's publication of one group, whose log id is `log`.
pub struct Publication {
    log: u32,
    coordinator: PublishCoordinator,
    /// Held across a whole handoff and across a drain's capture, so a
    /// drain never takes a step's audit events without its rows; released
    /// before the ordered write's I/O. It holds whether the publication is
    /// active: a discarded one takes no handoff and publishes nothing.
    handoff: Mutex<bool>,
    /// Held across a whole flush, so a flush starts only once every earlier
    /// one has settled: rows an earlier write failed to publish are back in
    /// the buffers for it to drain, and its success covers them.
    writing: Mutex<()>,
    /// How many times it was discarded: what was buffered before a discard
    /// is no longer here to flush.
    discards: AtomicU64,
    /// The erasure entries the replica applied, whose matching rows no
    /// file written from now on holds (RFC 0065 §6.7): the record sink's
    /// write filter reads it at every write.
    erased: Arc<Mutex<Erasures>>,
    /// The erasures changed since the buffers were last purged of them.
    unpurged: AtomicBool,
}

impl Publication {
    /// Publish through `records` and `events`. The record sink's
    /// inline triggers are held back until every event emitted so far is
    /// durable, as the local receiver's are.
    #[must_use]
    pub fn new(log: u32, records: ParquetRecordSink, events: SharedParquetAuditSink) -> Self {
        let barrier = events.clone();
        let quarantine = events.clone();
        let erased: Arc<Mutex<Erasures>> = Arc::default();
        let filter = Arc::clone(&erased);
        let records = records
            // A record already drained when an erasure applies, or handed
            // back for a retry, is checked again when it is written.
            .with_write_filter(Arc::new(move |record: &MinedRecord| {
                record
                    .ingest_position
                    .is_some_and(|position| lock_recover(&filter).matches(record, position.seq))
            }))
            // Flushing, not `settled`: no encode worker is on this path,
            // and a handoff must not leave rows past the ceiling while its
            // own events wait for a drain the handoff excludes.
            .with_audit_barrier(Box::new(move || barrier.barrier()))
            // RFC 0025 §3.3: a permanently rejected record quarantines to
            // the audit stream rather than wedging its partition.
            .with_audit_sink(Box::new(quarantine));
        let coordinator = PublishCoordinator::new(SharedParquetSink::new(records), events);
        Self {
            log,
            coordinator,
            handoff: Mutex::new(true),
            writing: Mutex::new(()),
            discards: AtomicU64::new(0),
            erased,
            unpurged: AtomicBool::new(false),
        }
    }

    /// Tell `stored` of each file it publishes, with the file's key and
    /// exactly its records.
    #[must_use]
    pub fn with_stored_files(self, stored: crate::publisher::StoredFiles) -> Self {
        Self {
            coordinator: self.coordinator.with_stored_files(stored),
            ..self
        }
    }

    /// Feed the RFC 0047 §3.3 graph from the rows it publishes.
    #[cfg(feature = "openfga")]
    #[must_use]
    pub fn with_graph_emitter(self, emitter: Arc<crate::graph_emitter::GraphEmitter>) -> Self {
        Self {
            coordinator: self.coordinator.with_graph_emitter(emitter),
            ..self
        }
    }

    /// The group's log id it publishes under.
    #[must_use]
    pub fn log(&self) -> u32 {
        self.log
    }

    /// Hand `audit`, then `rows`, to the publish path.
    pub fn publish<'a>(
        &self,
        audit: impl IntoIterator<Item = &'a AuditEvent>,
        rows: impl IntoIterator<Item = &'a MinedRow>,
    ) {
        let active = lock_recover(&self.handoff);
        if !*active {
            return;
        }
        let mut events = self.coordinator.audit().clone();
        for event in audit {
            events.emit(event.clone());
        }
        // A snapshot, not the lock: an inline flush below runs the record
        // sink's write filter, which takes it.
        let erased = lock_recover(&self.erased).clone();
        for row in rows {
            if !erased.hides(row) {
                self.coordinator.emit_published(self.stamped(row));
            }
        }
    }

    /// Keep the rows `current`, the erasure entries the replica applied,
    /// match out of every file written from now on (RFC 0065 §6.7), the
    /// record sink's write filter included. Takes no lock a write holds
    /// across I/O, so it may run while `Kept` is held.
    pub(in crate::replicated::raft) fn set_erasures(&self, current: &Erasures) {
        let mut erased = lock_recover(&self.erased);
        if *erased != *current {
            current.clone_into(&mut erased);
            self.unpurged.store(true, Ordering::Release);
        }
    }

    /// Release the buffered records the erasures match since they last
    /// changed: the write filter already keeps them out of every file.
    pub(in crate::replicated::raft) fn purge_erased(&self) {
        if !self.unpurged.swap(false, Ordering::AcqRel) {
            return;
        }
        let erased = lock_recover(&self.erased).clone();
        if !erased.is_empty() {
            self.coordinator.record().drop_matching(|record| {
                record
                    .ingest_position
                    .is_some_and(|position| erased.matches(record, position.seq))
            });
        }
    }

    /// Stop: drop everything buffered, which releases its accounting, and
    /// take no handoff and run no flush until [`Self::resume`]. A flush
    /// already writing finishes first. What is dropped is still kept on
    /// the replica, and published again once it may publish.
    pub fn discard(&self) {
        let _writing = lock_recover(&self.writing);
        let mut active = lock_recover(&self.handoff);
        *active = false;
        self.discards.fetch_add(1, Ordering::Relaxed);
        // No other take is open: flushes hold `writing`. So abandoning this
        // one dooms no later drain.
        drop(self.coordinator.drain_all());
    }

    /// Which discard it is past: a flush [`Self::flush_since`] it publishes
    /// only what was buffered since then.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.discards.load(Ordering::Relaxed)
    }

    /// Take handoffs and run flushes again.
    pub fn resume(&self) {
        *lock_recover(&self.handoff) = true;
    }

    /// Signalled when the audit buffer reaches its ceiling, so the age
    /// sweep flushes it then rather than at its next tick.
    #[must_use]
    pub fn overflow(&self) -> Arc<Notify> {
        self.coordinator.audit().overflow_notify()
    }

    /// The records buffered and not yet published.
    #[must_use]
    pub fn buffered_records(&self) -> usize {
        self.coordinator.record().buffered_records()
    }

    /// Hand everything `kept` holds to the publish path, audit events
    /// first.
    pub fn publish_kept(&self, kept: &Kept) {
        self.publish(kept.audit(), kept.rows());
    }

    /// Publish what the age trigger has made due; `true` once everything
    /// drained is durable.
    #[must_use]
    pub fn flush_aged(&self) -> bool {
        let _writing = lock_recover(&self.writing);
        let drained = {
            let active = lock_recover(&self.handoff);
            if !*active {
                return false;
            }
            self.coordinator.drain_aged()
        };
        self.coordinator.write_ordered(drained, "age")
    }

    /// Publish everything buffered; `true` once it is all durable.
    #[must_use]
    pub fn flush_all(&self) -> bool {
        self.flush(None)
    }

    /// As [`Self::flush_all`], but `false` without writing anything once
    /// it was discarded after `generation`: what was buffered then may be
    /// gone, so its success would not cover it.
    #[must_use]
    pub fn flush_since(&self, generation: u64) -> bool {
        self.flush(Some(generation))
    }

    fn flush(&self, generation: Option<u64>) -> bool {
        let _writing = lock_recover(&self.writing);
        let drained = {
            let active = lock_recover(&self.handoff);
            // `discard` takes `writing`, so it cannot run between this
            // check and the drain.
            let discarded = generation.is_some_and(|at| self.generation() != at);
            if !*active || discarded {
                return false;
            }
            self.coordinator.drain_all()
        };
        let written = self.coordinator.write_ordered(drained, "barrier");
        // Rows the writer rejects are quarantined during that write, and the
        // events recording them are emitted after its audit write.
        let _handoff = lock_recover(&self.handoff);
        written && self.coordinator.audit().barrier()
    }

    /// `row`'s record, carrying its position in this group's log.
    fn stamped(&self, row: &MinedRow) -> MinedRecord {
        MinedRecord {
            ingest_position: Some(IngestPosition {
                group: self.log,
                seq: row.position.seq,
                index: row.position.index,
            }),
            ..row.record.clone()
        }
    }
}

#[cfg(test)]
pub(in crate::replicated::raft) mod held;
#[cfg(test)]
pub(in crate::replicated::raft) mod tests;
