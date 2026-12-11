use std::collections::BTreeMap;

use openraft::EntryPayload;
use openraft::vote::leader_id_std::CommittedLeaderId;
use ourios_wal::{Control, RaftLogId};
use uuid::Uuid;

use super::{View, stale};
use crate::replicated::raft::codec::wal_id;
use crate::replicated::raft::controls::HeldControls;
use crate::replicated::raft::mining::tests::{HeldLog, with_threshold};
use crate::replicated::raft::snapshot_record::{
    GroupMinerConfig, GroupSnapshot, GroupState, SnapshotMeta,
};
use crate::replicated::raft::transport::propose::{ProposedCheckpoint, ProposedEntry, Report};
use crate::replicated::raft::types::{Entry, GroupEntry, LogId, NodeId};
use ourios_wal::{Published, PublishedRun};

fn id(term: u64, index: u64) -> LogId {
    LogId {
        leader_id: CommittedLeaderId::new(term),
        index,
    }
}

fn flusher() -> NodeId {
    NodeId::from(Uuid::from_u128(7))
}

const CONFIG: u8 = 0x04;
const ASSIGNMENT: u8 = 0x01;

/// A leader's log of entries 1 to 10 in term 2, the first miner
/// configuration at `configured`, a flusher assignment at 2, and `more`.
struct Log {
    controls: BTreeMap<u64, Control>,
    entries: HeldLog,
}

impl Log {
    fn configured_at(configured: u64) -> Self {
        let mut controls =
            BTreeMap::from([(configured, Control::MinerConfig(with_threshold(0.7)))]);
        controls.insert(2, Control::FlusherAssignment(*flusher().uuid().as_bytes()));
        let entries = (1..=10)
            .map(|index| {
                let payload = match controls.get(&index) {
                    Some(control) => EntryPayload::Normal(GroupEntry::Control(control.clone())),
                    None => EntryPayload::Blank,
                };
                (
                    index,
                    Entry {
                        log_id: id(2, index),
                        payload,
                    },
                )
            })
            .collect();
        Self {
            controls,
            entries: HeldLog(entries),
        }
    }

    fn with(mut self, index: u64, control: Control) -> Self {
        self.controls.insert(index, control);
        self
    }

    fn held(&self) -> HeldControls {
        HeldControls::new(std::sync::Arc::new(self.controls.clone()), 0)
    }
}

fn snapshot_at(cut: LogId) -> GroupSnapshot {
    GroupSnapshot {
        meta: SnapshotMeta {
            last_log_id: Some(cut),
            ..SnapshotMeta::default()
        },
        state: GroupState {
            flusher: Some(flusher()),
            highest_kind: CONFIG,
            id_block: None,
            miner_config: Some(GroupMinerConfig::new(with_threshold(0.7)).expect("valid")),
        },
    }
}

fn report(mined: Option<LogId>, cut: Option<(LogId, u8)>) -> Report {
    Report {
        proposer: flusher(),
        mined,
        unstarted: 0,
        entry: cut.map(|(cut, highest_kind)| {
            ProposedEntry::Checkpoint(ProposedCheckpoint { cut, highest_kind })
        }),
    }
}

/// Check `report` against `log`, its snapshot `snapshot` and its commit
/// index `committed`.
fn checked(
    log: &Log,
    snapshot: Option<&GroupSnapshot>,
    committed: u64,
    report: &Report,
) -> Result<(), String> {
    let held = log.held();
    let view = View {
        snapshot,
        applied: snapshot.and_then(|s| s.meta.last_log_id),
        held: &held,
        committed: Some(id(2, committed)),
        log: &log.entries,
    };
    stale(report, &view)
}

#[test]
fn a_checkpoint_at_a_committed_entry_past_the_last_cut_is_fresh() {
    let log = Log::configured_at(1);
    let fresh = report(Some(id(2, 10)), Some((id(2, 8), CONFIG)));
    assert_eq!(checked(&log, None, 10, &fresh), Ok(()));
    let bare = report(Some(id(2, 10)), None);
    assert_eq!(checked(&log, None, 10, &bare), Ok(()), "a report alone");
}

/// RFC 0065 §6.8 check 5's report arm: `mined` present and at or above
/// the last applied cut.
#[test]
fn a_report_without_mined_or_below_the_last_cut_is_stale() {
    let log = Log::configured_at(1);
    let snapshot = snapshot_at(id(2, 5));
    assert!(checked(&log, None, 10, &report(None, None)).is_err());
    assert!(checked(&log, Some(&snapshot), 10, &report(Some(id(2, 4)), None)).is_err());
    assert_eq!(
        checked(&log, Some(&snapshot), 10, &report(Some(id(2, 5)), None)),
        Ok(())
    );
}

/// The cut must be an entry the log holds, under its term, at or below
/// the commit index.
#[test]
fn a_cut_not_a_committed_entry_of_the_log_is_stale() {
    let log = Log::configured_at(1);
    let mined = Some(id(2, 10));
    for cut in [id(2, 11), id(3, 8)] {
        assert!(
            checked(&log, None, 10, &report(mined, Some((cut, CONFIG)))).is_err(),
            "{cut}"
        );
    }
    let above_commit = report(mined, Some((id(2, 8), CONFIG)));
    assert!(checked(&log, None, 7, &above_commit).is_err());
}

/// The cut must be above the last applied cut and above every cut a
/// checkpoint entry after it proposes.
#[test]
fn a_cut_not_above_every_earlier_cut_is_stale() {
    let mined = Some(id(2, 10));
    let snapshot = snapshot_at(id(2, 6));
    let log = Log::configured_at(1);
    assert!(
        checked(
            &log,
            Some(&snapshot),
            10,
            &report(mined, Some((id(2, 6), CONFIG)))
        )
        .is_err()
    );
    let proposed = Control::Checkpoint {
        proposer: *flusher().uuid().as_bytes(),
        cut: wal_id(&id(2, 8)),
        highest_kind: CONFIG,
    };
    let log = Log::configured_at(1).with(9, proposed);
    assert!(checked(&log, None, 10, &report(mined, Some((id(2, 8), CONFIG)))).is_err());
    assert_eq!(
        checked(&log, None, 10, &report(mined, Some((id(2, 9), CONFIG)))),
        Ok(())
    );
}

/// The highest kind must be the log's at the cut, and a miner
/// configuration in force there.
#[test]
fn a_cut_of_another_highest_kind_or_without_a_configuration_is_stale() {
    let mined = Some(id(2, 10));
    let log = Log::configured_at(1);
    assert!(checked(&log, None, 10, &report(mined, Some((id(2, 8), ASSIGNMENT)))).is_err());
    let late = Log::configured_at(5);
    assert!(
        checked(
            &late,
            None,
            10,
            &report(mined, Some((id(2, 4), ASSIGNMENT)))
        )
        .is_err(),
        "no configuration in force at the cut"
    );
    assert_eq!(
        checked(&late, None, 10, &report(mined, Some((id(2, 5), CONFIG)))),
        Ok(())
    );
}

/// The `RaftLogId` ordering the cut comparisons rely on is the log id's.
#[test]
fn raft_log_ids_order_as_log_ids() {
    assert!(wal_id(&id(2, 9)) > wal_id(&id(2, 8)));
    assert!(wal_id(&id(3, 1)) > wal_id(&id(2, 8)));
    assert_eq!(wal_id(&id(2, 8)), RaftLogId { term: 2, index: 8 });
}

/// The snapshot of a checkpoint just applied can lag its cut while it is
/// built: freshness is checked against the applied cut.
#[test]
fn a_report_below_an_applied_cut_the_snapshot_lags_is_stale() {
    let log = Log::configured_at(1);
    let held = log.held();
    let snapshot = snapshot_at(id(2, 5));
    let view = View {
        snapshot: Some(&snapshot),
        applied: Some(id(2, 7)),
        held: &held,
        committed: Some(id(2, 10)),
        log: &log.entries,
    };
    assert!(stale(&report(Some(id(2, 6)), None), &view).is_err());
    assert!(stale(&report(Some(id(2, 10)), Some((id(2, 7), CONFIG))), &view).is_err());
    assert_eq!(
        stale(&report(Some(id(2, 10)), Some((id(2, 8), CONFIG))), &view),
        Ok(())
    );
}

/// Reading the log at an entry its snapshot covers gives the snapshot's
/// state there rather than a reversed range.
#[test]
fn at_an_entry_the_snapshot_covers_is_the_snapshots() {
    let log = Log::configured_at(1);
    let held = log.held();
    let snapshot = snapshot_at(id(2, 8));

    let at = held.at(Some(&snapshot), 5);

    assert_eq!(at.highest_kind, CONFIG);
    assert!(at.configured);
}

impl Log {
    /// The log with a batch entry at each of `indexes`.
    fn with_batches(mut self, indexes: &[u64]) -> Self {
        use crate::replicated::raft::mining::tests::{batch_at, corpus, time};
        let lines = corpus();
        for &index in indexes {
            let batch = batch_at(time(1), "acme", &lines[..1]);
            self.entries.0.insert(
                index,
                Entry {
                    log_id: id(2, index),
                    payload: EntryPayload::Normal(batch),
                },
            );
        }
        self
    }
}

fn published(mined: LogId, runs: &[(u64, u32)]) -> Report {
    Report {
        proposer: flusher(),
        mined: Some(mined),
        unstarted: 0,
        entry: Some(ProposedEntry::Published(Published {
            proposer: *flusher().uuid().as_bytes(),
            key: "data/tenant_id=acme/f.parquet".to_owned(),
            runs: runs
                .iter()
                .map(|&(seq, first_index)| PublishedRun {
                    seq,
                    first_index,
                    count: 1,
                })
                .collect(),
        })),
    }
}

/// RFC 0065 §6.8 check 5's published arm: every run names a batch entry
/// of the log at or below the commit index, above the last applied cut.
#[test]
fn a_published_entry_naming_committed_batches_past_the_last_cut_is_fresh() {
    let log = Log::configured_at(1).with_batches(&[6, 8]);
    let snapshot = snapshot_at(id(2, 5));
    let fresh = published(id(2, 10), &[(6, 0), (8, 2)]);
    assert_eq!(checked(&log, Some(&snapshot), 10, &fresh), Ok(()));
}

#[test]
fn a_published_entry_naming_anything_else_is_stale() {
    let log = Log::configured_at(1).with_batches(&[4, 6, 8]);
    let snapshot = snapshot_at(id(2, 5));
    for (runs, why) in [
        (&[(4, 0)][..], "a batch at or below the last cut"),
        (&[(6, 0), (7, 0)][..], "an entry that is no batch"),
        (&[(2, 0)][..], "a control entry"),
        (&[(11, 0)][..], "past the log"),
    ] {
        let report = published(id(2, 10), runs);
        assert!(
            checked(&log, Some(&snapshot), 10, &report).is_err(),
            "{why}"
        );
    }
    let above_commit = published(id(2, 10), &[(8, 0)]);
    assert!(checked(&log, Some(&snapshot), 7, &above_commit).is_err());
}
