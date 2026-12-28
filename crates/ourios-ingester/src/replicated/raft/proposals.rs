//! The leader's side of `Propose` (RFC 0065 §6.8): it takes a flusher's
//! report and checkpoint only while it hosts and leads the group, from the
//! flusher its log names, and only when nothing in them is behind its log.
//! Every replica checks the proposer and the cut again when it applies the
//! entry (§6.5), so these checks only keep out of the log entries every
//! replica would ignore.

use std::collections::BTreeMap;
use std::sync::Arc;

use openraft::async_runtime::WatchReceiver as _;
use openraft::errors::{ClientWriteError, RaftError};
use ourios_wal::{Control, Published};

use super::codec::{raft_id, wal_id};
use super::controls::HeldControls;
use super::flusher::{self, Gate};
use super::host::{GroupHost, GroupRaft};
use super::id_blocks::{Reported, Reports};
use super::learners::{Group, KindChanges, Tail};
use super::log_store::GroupLogReader;
use super::mining::GroupLogRead;
use super::snapshot_record::GroupSnapshot;
use super::state_machine::GroupSm;
use super::transport::Peers;
use super::transport::propose::{ProposeTarget, Proposed, Refusal};
use super::transport::propose::{ProposedCheckpoint, ProposedEntry, Report};
use super::types::{GroupEntry, LogId};

/// A node's groups, as `Propose` reaches them.
pub struct Proposals {
    groups: Arc<BTreeMap<u32, Hosted>>,
}

/// One group this node hosts.
#[derive(Clone)]
pub(super) struct Hosted {
    raft: GroupRaft,
    log: GroupLogReader,
    sm: GroupSm,
    /// One proposal at a time: check 5 and the append see one log.
    one: Arc<tokio::sync::Mutex<()>>,
    /// The latest report it accepted.
    reports: Reports,
    /// How the kind gate asks the members which kinds they read.
    peers: Peers,
    /// Held from the kind gate until a new kind's entry commits.
    kinds: KindChanges,
}

impl Proposals {
    /// The groups `host` runs, gating a new kind through `peers`.
    #[must_use]
    pub fn new(host: &GroupHost, peers: &Peers) -> Self {
        let groups = host
            .groups()
            .filter_map(|group| {
                let hosted = Hosted {
                    raft: host.raft(group)?.clone(),
                    log: host.log(group)?.clone(),
                    sm: host.state_machine(group)?.clone(),
                    one: Arc::default(),
                    reports: Reports::default(),
                    peers: peers.clone(),
                    kinds: KindChanges::default(),
                };
                Some((group, hosted))
            })
            .collect();
        Self {
            groups: Arc::new(groups),
        }
    }
}

#[cfg(test)]
impl Proposals {
    /// Hold `group`'s proposal lock, so a proposal queues behind it.
    pub(super) async fn held(&self, group: u32) -> tokio::sync::OwnedMutexGuard<()> {
        let hosted = self.groups.get(&group).expect("hosted");
        Arc::clone(&hosted.one).lock_owned().await
    }
}

impl Proposals {
    /// `group`, if this node hosts it, for the other leader-side calls
    /// that share its lock and its kind gate.
    pub(super) fn hosted(&self, group: u32) -> Option<Hosted> {
        self.groups.get(&group).cloned()
    }

    /// The reports `group`'s leader accepted, which its steward tops the
    /// group's id blocks up from.
    #[must_use]
    pub fn reports(&self, group: u32) -> Option<Reports> {
        self.groups.get(&group).map(|hosted| hosted.reports.clone())
    }

    /// The lock `group`'s steward holds while it changes the learners.
    #[must_use]
    pub fn kind_changes(&self, group: u32) -> Option<KindChanges> {
        self.groups.get(&group).map(|hosted| hosted.kinds.clone())
    }
}

impl ProposeTarget for Proposals {
    fn propose(
        &self,
        proposed: Proposed,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Option<LogId>, Refusal>> + Send>>
    {
        let hosted = self.groups.get(&proposed.group).cloned();
        Box::pin(async move {
            let Some(hosted) = hosted else {
                return Err(Refusal::NotHosted);
            };
            hosted.propose(proposed.report).await
        })
    }
}

impl Hosted {
    /// Checks 2 to 5 in order, then the checkpoint's append, all under the
    /// group's lock, so a proposal that waited for it is checked against
    /// the leadership and the flusher as they are once it runs.
    async fn propose(&self, report: Result<Report, String>) -> Result<Option<LogId>, Refusal> {
        let _one = self.one.lock().await;
        self.leads()?;
        let report = report.map_err(Refusal::Malformed)?;
        let group = Group {
            raft: &self.raft,
            log: &self.log,
            sm: &self.sm,
        };
        named(group, &report)?;
        self.fresh(&report).map_err(Refusal::Stale)?;
        let appended = match Self::new_kind(&report, group.controls().highest_kind) {
            Some(kind) => {
                let _changing = self.kinds.hold().await;
                self.admit(kind).await?;
                // The gate's round awaited the members: checks 2, 4 and 5
                // again, against the leadership and the log as they are now.
                self.leads()?;
                named(group, &report)?;
                self.fresh(&report).map_err(Refusal::Stale)?;
                self.append(&report).await?
            }
            None => self.append(&report).await?,
        };
        // Only an accepted request counts toward the top-up.
        if let Some(mined) = report.mined {
            self.reports.record(Reported {
                proposer: report.proposer,
                mined,
                unstarted: report.unstarted,
            });
        }
        Ok(appended)
    }

    /// Append `report`'s entry, if it carries one; its committed log id.
    async fn append(&self, report: &Report) -> Result<Option<LogId>, Refusal> {
        let control = match &report.entry {
            None => return Ok(None),
            Some(ProposedEntry::Checkpoint(ProposedCheckpoint { cut, highest_kind })) => {
                Control::Checkpoint {
                    proposer: *report.proposer.uuid().as_bytes(),
                    cut: wal_id(cut),
                    highest_kind: *highest_kind,
                }
            }
            Some(ProposedEntry::Published(published)) => Control::Published(published.clone()),
        };
        match self.write(control).await {
            Ok(log_id) => Ok(Some(log_id)),
            Err(Unwritten::NotLeader(leader)) => Err(Refusal::NotLeader { leader }),
            Err(Unwritten::Failed(why)) => Err(Refusal::Failed(why)),
        }
    }

    /// Append `control` with `client_write`; its committed log id.
    pub(super) async fn write(&self, control: Control) -> Result<LogId, Unwritten> {
        match self.raft.client_write(GroupEntry::Control(control)).await {
            Ok(written) => Ok(written.log_id),
            Err(RaftError::APIError(ClientWriteError::ForwardToLeader(forward))) => {
                Err(Unwritten::NotLeader(forward.leader_node))
            }
            Err(e) => Err(Unwritten::Failed(e.to_string())),
        }
    }

    /// One proposal or erasure at a time on the group.
    pub(super) async fn one(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.one.lock().await
    }

    /// The highest kind the group's log has held.
    pub(super) fn highest_kind(&self) -> u8 {
        Group {
            raft: &self.raft,
            log: &self.log,
            sm: &self.sm,
        }
        .controls()
        .highest_kind
    }

    /// Held from the kind gate until a new kind's entry commits.
    pub(super) async fn hold_kinds(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.kinds.hold().await
    }

    /// The kind gate's round for `kind` (§6.5).
    pub(super) async fn gate(&self, kind: u8) -> Gate {
        let metrics = self.raft.metrics().borrow_watched().clone();
        let tail = Tail {
            placed: &[],
            peers: &self.peers,
            patience: flusher::PATIENCE,
        };
        flusher::gate(&self.raft, &metrics, tail, kind).await
    }

    /// The kind of `report`'s entry when the log has never held it, which
    /// the kind gate must admit first (§6.5). A checkpoint's kind is below
    /// the configuration a checkpoint needs in force, so only a published
    /// entry's can be new.
    fn new_kind(report: &Report, highest_kind: u8) -> Option<u8> {
        let kind = match report.entry {
            Some(ProposedEntry::Published(_)) => Published::KIND,
            _ => return None,
        };
        (kind > highest_kind).then_some(kind)
    }

    /// Check 6: the kind gate admits `kind`, else `kind_unsupported`, or
    /// `not_leader` once the term changed during its round.
    async fn admit(&self, kind: u8) -> Result<(), Refusal> {
        match self.gate(kind).await {
            Gate::Reads => Ok(()),
            Gate::Held(_) => Err(Refusal::KindUnsupported),
            Gate::Deposed => self.leads().and(Err(Refusal::NotLeader { leader: None })),
        }
    }

    /// Check 5 against the log as it stands.
    fn fresh(&self, report: &Report) -> Result<(), String> {
        let held = self.log.held_controls();
        let snapshot = self.sm.snapshot();
        let applied = *self.sm.checkpoints().borrow();
        let view = View {
            snapshot: snapshot.as_ref(),
            applied,
            held: &held,
            committed: self.raft.metrics().borrow_watched().local_committed,
            log: &self.log,
        };
        stale(report, &view)
    }

    /// Check 2: this node leads the group, else the leader it knows of.
    fn leads(&self) -> Result<(), Refusal> {
        self.leader()
            .map_err(|leader| Refusal::NotLeader { leader })
    }

    /// `Ok` while this node leads the group, else the leader it knows of.
    pub(super) fn leader(&self) -> Result<(), Option<String>> {
        let metrics = self.raft.metrics().borrow_watched().clone();
        match metrics.current_leader {
            Some(leader) if leader == metrics.id => Ok(()),
            leader => Err(leader.and_then(|leader| {
                let membership = metrics.membership_config.membership();
                membership.get_node(&leader).cloned()
            })),
        }
    }
}

/// Why `client_write` appended nothing that is known.
pub(super) enum Unwritten {
    /// This node no longer leads, naming the leader it knows of.
    NotLeader(Option<String>),
    /// The entry may have been appended.
    Failed(String),
}

impl Hosted {}

/// Check 4: `report`'s proposer is the flusher `group`'s log names.
fn named(group: Group<'_>, report: &Report) -> Result<(), Refusal> {
    if group.controls().flusher == Some(report.proposer) {
        Ok(())
    } else {
        Err(Refusal::NotFlusher)
    }
}

/// The leader's log as check 5 reads it.
pub(super) struct View<'a> {
    /// The snapshot at the last checkpoint it applied.
    pub(super) snapshot: Option<&'a GroupSnapshot>,
    /// The cut of the last checkpoint it applied, which the snapshot can
    /// lag while it is being built.
    pub(super) applied: Option<LogId>,
    /// The control entries its log holds, committed or not.
    pub(super) held: &'a HeldControls,
    /// Its commit index.
    pub(super) committed: Option<LogId>,
    pub(super) log: &'a dyn GroupLogRead,
}

/// Check 5: `report`'s `mined` is at or above the last applied cut, and
/// its checkpoint, if any, cuts at an entry of the log at or below the
/// commit index, above the last applied cut and every cut the log
/// proposes after it, with the log's highest kind there and a miner
/// configuration in force there; a published entry's runs must each name
/// a committed batch entry above that cut. Why it is stale, otherwise.
pub(super) fn stale(report: &Report, view: &View<'_>) -> Result<(), String> {
    let last_cut = view
        .applied
        .max(view.snapshot.and_then(|s| s.meta.last_log_id));
    match report.mined {
        None => Err("the report names no entry its miner followed".to_owned()),
        Some(mined) if Some(mined) < last_cut => {
            Err(format!("its miner followed {mined}, below the last cut"))
        }
        Some(_) => match &report.entry {
            None => Ok(()),
            Some(ProposedEntry::Checkpoint(checkpoint)) => stale_cut(*checkpoint, last_cut, view),
            Some(ProposedEntry::Published(published)) => stale_runs(published, last_cut, view),
        },
    }
}

/// Check 5's published arm: every run's `seq` is the log index of a batch
/// entry of the log at or below the commit index, above `last_cut`.
fn stale_runs(
    published: &Published,
    last_cut: Option<LogId>,
    view: &View<'_>,
) -> Result<(), String> {
    let above = last_cut.map_or(0, |cut| cut.index);
    // Runs are ascending, so each distinct `seq` is checked once.
    let mut seqs: Vec<u64> = published.runs.iter().map(|run| run.seq).collect();
    seqs.dedup();
    match seqs
        .into_iter()
        .find(|&seq| !(seq > above && is_committed_batch(view, seq)))
    {
        Some(seq) => Err(format!(
            "seq {seq} is no committed batch entry above the last cut"
        )),
        None => Ok(()),
    }
}

/// Whether the entry at `index` is a batch at or below the commit index.
fn is_committed_batch(view: &View<'_>, index: u64) -> bool {
    let committed = view.committed.is_some_and(|c| index <= c.index);
    committed && view.log.is_batch(index)
}

/// Check 5's checkpoint arm, `last_cut` being the last applied one.
fn stale_cut(
    ProposedCheckpoint { cut, highest_kind }: ProposedCheckpoint,
    last_cut: Option<LogId>,
    view: &View<'_>,
) -> Result<(), String> {
    let held = view.log.entry(cut.index).map(|entry| entry.log_id);
    if held != Some(cut) || view.committed.is_none_or(|c| cut.index > c.index) {
        return Err(format!("the cut {cut} is no committed entry of the log"));
    }
    let proposed = view.held.proposed_after(view.snapshot).map(raft_id);
    if Some(cut) <= last_cut.max(proposed) {
        return Err(format!("the cut {cut} is not above the last one"));
    }
    let at = view.held.at(view.snapshot, cut.index);
    if at.highest_kind != highest_kind {
        return Err(format!(
            "the log's highest kind at {cut} is {}, not {highest_kind}",
            at.highest_kind
        ));
    }
    if !at.configured {
        return Err(format!("no miner configuration is in force at {cut}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
