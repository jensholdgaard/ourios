//! A flusher announcing the files it publishes (RFC 0065 §6.7): once a
//! file's write has succeeded, it proposes a published entry naming the
//! file's key and the positions it holds, so tail reads stop serving those
//! rows and list the file instead.

use std::sync::PoisonError;
use std::time::Duration;

use ourios_core::record::MinedRecord;
use ourios_wal::{Control, MAX_KEY_LEN, Published, PublishedRun};
use tokio::sync::mpsc;

use super::flusher::PATIENCE;
use super::proposer::Delivered;
use super::proposing::Proposing;
use super::reporting::Latest;
use super::transport::propose::{ProposedEntry, Report};

/// The most runs one entry carries: with the longest key, its frame fits
/// the WAL's cap.
const MAX_RUNS: usize = (Control::MAX_BYTES - 1 - 16 - 2 - MAX_KEY_LEN - 4) / RUN_BYTES;

const RUN_BYTES: usize = 8 + 4 + 4;

/// How many stored files' entries wait to reach the leader before the
/// next one is dropped: they wait only while no leader takes them, and a
/// dropped one loses nothing, its rows served from the tail until a
/// checkpoint passes them (§6.6).
pub(super) const PENDING: usize = 4096;

/// The runs `records` hold in the group log whose id is `log`: ascending,
/// each a stretch of consecutive records of one batch, a position held
/// twice counted once.
pub(super) fn runs_of(log: u32, records: &[MinedRecord]) -> Vec<PublishedRun> {
    let mut positions: Vec<(u64, u32)> = records
        .iter()
        .filter_map(|record| record.ingest_position)
        .filter(|position| position.group == log)
        .map(|position| (position.seq, position.index))
        .collect();
    positions.sort_unstable();
    positions.dedup();
    let mut runs: Vec<PublishedRun> = Vec::new();
    for (seq, index) in positions {
        match runs.last_mut() {
            Some(run) if extends(run, seq, index) => run.count += 1,
            _ => runs.push(PublishedRun {
                seq,
                first_index: index,
                count: 1,
            }),
        }
    }
    runs
}

/// Whether the record at `index` of the batch at `seq` comes right after
/// `run`'s last.
fn extends(run: &PublishedRun, seq: u64, index: u32) -> bool {
    run.seq == seq && u64::from(run.first_index) + u64::from(run.count) == u64::from(index)
}

/// `runs` as `proposer`'s published entries naming `key`, as many as it
/// takes for each to fit a WAL frame; none without runs.
pub(super) fn entries(proposer: [u8; 16], key: &str, runs: &[PublishedRun]) -> Vec<Published> {
    chunked(proposer, key, runs, MAX_RUNS)
}

fn chunked(
    proposer: [u8; 16],
    key: &str,
    runs: &[PublishedRun],
    per_entry: usize,
) -> Vec<Published> {
    runs.chunks(per_entry)
        .map(|chunk| Published {
            proposer,
            key: key.to_owned(),
            runs: chunk.to_vec(),
        })
        .collect()
}

/// A file the flusher stored: its key and the runs it holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Stored {
    pub(super) key: String,
    pub(super) runs: Vec<PublishedRun>,
}

/// One group's flusher proposing a published entry for each file it
/// stores, one at a time, in the order stored.
pub(super) struct Announcing {
    proposing: Proposing,
    latest: Latest,
    /// How long it waits before proposing an entry again.
    retry: Duration,
}

impl Announcing {
    pub(super) fn new(proposing: Proposing, latest: Latest) -> Self {
        Self {
            proposing,
            latest,
            retry: PATIENCE,
        }
    }

    /// Propose each file `files` names until its sender is dropped.
    pub(super) async fn run(self, mut files: mpsc::Receiver<Stored>) {
        let proposer = *self.proposing.replica().uuid().as_bytes();
        while let Some(file) = files.recv().await {
            for entry in entries(proposer, &file.key, &file.runs) {
                self.announce(&entry, &files).await;
            }
        }
    }

    /// Propose `entry` until it is accepted or no longer of use, or the
    /// flusher stops sending files.
    async fn announce(&self, entry: &Published, files: &mpsc::Receiver<Stored>) {
        while !files.is_closed() && self.proposing.named() {
            // The cut is read again at each try: a checkpoint can apply
            // while one waits, and the leader refuses a run it passed.
            let applied = self.proposing.applied_cut().map(|cut| cut.index);
            let Some(left) = uncovered(entry, applied) else {
                return;
            };
            let delivered = match self.report(&left) {
                Some(report) => self.proposing.announce(&report).await,
                None => None,
            };
            if after(delivered.as_ref()) == Step::Done {
                return;
            }
            tokio::time::sleep(self.retry).await;
        }
    }

    /// The flusher's current report carrying `entry`; `None` before its
    /// miner followed an entry.
    fn report(&self, entry: &Published) -> Option<Report> {
        let base = self
            .latest
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()?;
        Some(Report {
            entry: Some(ProposedEntry::Published(entry.clone())),
            ..base
        })
    }
}

/// `entry` with only the runs above `applied`, the cut of the last
/// checkpoint the replica applied; `None` when none is. A run at or below
/// it is in the store, which serves its rows alone, and the leader refuses
/// a whole entry naming one as stale.
fn uncovered(entry: &Published, applied: Option<u64>) -> Option<Published> {
    let above = applied.unwrap_or(0);
    let runs: Vec<PublishedRun> = entry
        .runs
        .iter()
        .filter(|run| run.seq > above)
        .copied()
        .collect();
    (!runs.is_empty()).then(|| Published {
        runs,
        ..entry.clone()
    })
}

/// What to do with an entry after one proposal of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Done,
    Again,
}

/// Again while the leader holds the kind back (§6.8 check 6), no leader
/// took it, there was nothing to send yet, the leader found it stale (its
/// cut can be ahead of the replica's, which drops the runs it passed once
/// that checkpoint applies here), or it named another flusher: that can be
/// an assignment it has not committed, which a later leader drops, and
/// the loop ends anyway once the applied assignment no longer names this
/// replica. Done once accepted. A `malformed` refusal is done too:
/// `entries` builds only what check 3 accepts, so it would be a version
/// skew that a retry cannot mend.
fn after(delivered: Option<&Delivered>) -> Step {
    match delivered {
        Some(Delivered::Accepted { .. } | Delivered::Malformed(_)) => Step::Done,
        None
        | Some(
            Delivered::KindUnsupported
            | Delivered::Undelivered(_)
            | Delivered::Stale(_)
            | Delivered::NotFlusher { .. },
        ) => Step::Again,
    }
}

#[cfg(test)]
mod tests;
