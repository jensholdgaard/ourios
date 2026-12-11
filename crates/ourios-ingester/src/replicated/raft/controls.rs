//! What a group log's control entries say (RFC 0065 §6.5), alone or over
//! the group's snapshot.

use std::collections::BTreeMap;
use std::sync::Arc;

use ourios_wal::{Control, MinerConfigV1, RaftLogId};
use uuid::Uuid;

use super::id_blocks::Ahead;
use super::snapshot_record::{GroupMinerConfig, GroupSnapshot, IdBlock};
use super::types::NodeId;

/// The control entries a log held at one read, and the highest kind it
/// had purged.
#[derive(Debug, Clone, Default)]
pub struct HeldControls {
    /// Shared with the log until it next writes a control, so taking a
    /// view copies nothing under the index lock (#1214).
    controls: Arc<BTreeMap<u64, Control>>,
    purged_kind: u8,
}

/// The control entries a group log holds, by index, and the highest kind
/// it has purged. The map is shared with the views readers hold
/// ([`HeldControls`]): taking one copies nothing, and a write while one is
/// held copies the map once, the view keeping what it saw (#1214).
#[derive(Debug, Default)]
pub(super) struct ControlHistory {
    controls: Arc<BTreeMap<u64, Control>>,
    /// The highest control kind purged: a purged entry was committed, so
    /// the log still holds its kind (§6.5).
    purged_kind: u8,
}

impl ControlHistory {
    pub(super) fn insert(&mut self, index: u64, control: Control) {
        Arc::make_mut(&mut self.controls).insert(index, control);
    }

    /// Drop the controls at or above `index`, touching the map only if it
    /// holds any: an append past them, the common case, copies nothing.
    pub(super) fn drop_from(&mut self, index: u64) {
        if self.controls.range(index..).next().is_some() {
            Arc::make_mut(&mut self.controls).split_off(&index);
        }
    }

    /// Drop the controls at or below `upto`, keeping their highest kind.
    pub(super) fn purge(&mut self, upto: u64) {
        if self.controls.range(..=upto).next().is_none() {
            return;
        }
        let kept = Arc::make_mut(&mut self.controls).split_off(&(upto + 1));
        let purged = std::mem::replace(&mut self.controls, Arc::new(kept));
        self.purged_kind = purged
            .values()
            .map(Control::kind)
            .fold(self.purged_kind, u8::max);
    }

    /// A view of it as it is now.
    pub(super) fn held(&self) -> HeldControls {
        HeldControls::new(Arc::clone(&self.controls), self.purged_kind)
    }
}

impl HeldControls {
    pub(super) fn new(controls: Arc<BTreeMap<u64, Control>>, purged_kind: u8) -> Self {
        Self {
            controls,
            purged_kind,
        }
    }

    /// Whether `other` is the same history, not a copy of it.
    #[cfg(test)]
    pub(super) fn shares(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.controls, &other.controls)
    }

    /// The view of the controls in the log, over `snapshot`'s where it has
    /// one: the snapshot holds every control at or below its last entry,
    /// though the log may have purged them.
    pub(super) fn over(&self, snapshot: Option<&GroupSnapshot>) -> LogControls {
        let committed_kind = snapshot.map_or(self.purged_kind, |s| {
            s.state.highest_kind.max(self.purged_kind)
        });
        let highest_kind = self
            .controls
            .values()
            .map(Control::kind)
            .fold(committed_kind, u8::max);
        let introduced = self
            .controls
            .iter()
            .find(|(_, c)| c.kind() == highest_kind && highest_kind > committed_kind)
            .map(|(&index, _)| index);
        let after = first_after(snapshot);
        let after_snapshot = || self.controls.range(after..).rev().map(|(_, c)| c);
        let flusher = after_snapshot().find_map(|c| match c {
            Control::FlusherAssignment(replica) => Some(NodeId::from(Uuid::from_bytes(*replica))),
            Control::Checkpoint { .. }
            | Control::IdBlock { .. }
            | Control::MinerConfig(_)
            | Control::Published(_)
            | Control::Erasure(_) => None,
        });
        let miner_config = after_snapshot().find_map(|c| match c {
            Control::MinerConfig(body) => Some(*body),
            Control::FlusherAssignment(_)
            | Control::Checkpoint { .. }
            | Control::IdBlock { .. }
            | Control::Published(_)
            | Control::Erasure(_) => None,
        });
        LogControls {
            highest_kind,
            introduced,
            flusher: flusher.or_else(|| snapshot.and_then(|s| s.state.flusher)),
            miner_config: miner_config.or_else(|| {
                snapshot.and_then(|s| s.state.miner_config.map(GroupMinerConfig::body))
            }),
        }
    }

    /// The id blocks of [`Ahead::of`]: `snapshot`'s latest block and every
    /// one after it in the log that a replica would apply.
    pub(super) fn blocks_over(&self, snapshot: Option<&GroupSnapshot>) -> Ahead {
        let start = Ahead::starting(snapshot.and_then(|s| s.state.id_block));
        self.controls
            .range(first_after(snapshot)..)
            .fold(start, |ahead, (_, control)| match *control {
                Control::IdBlock { after, through } => ahead.then(IdBlock::new(after, through)),
                Control::FlusherAssignment(_)
                | Control::Checkpoint { .. }
                | Control::MinerConfig(_)
                | Control::Published(_)
                | Control::Erasure(_) => ahead,
            })
    }
}

/// What a log, over its snapshot, says at an entry above the snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct AtEntry {
    /// The highest control kind through the entry.
    pub(super) highest_kind: u8,
    /// Whether a miner configuration is in force there.
    pub(super) configured: bool,
}

impl HeldControls {
    /// What the log over `snapshot` says at `index`, an entry after the
    /// snapshot.
    pub(super) fn at(&self, snapshot: Option<&GroupSnapshot>, index: u64) -> AtEntry {
        let from = first_after(snapshot);
        // An entry the snapshot covers reads as the snapshot's state.
        let through = || {
            let range = (from <= index).then(|| self.controls.range(from..=index));
            range.into_iter().flatten().map(|(_, c)| c)
        };
        let snapshot_kind = snapshot.map_or(0, |s| s.state.highest_kind);
        AtEntry {
            highest_kind: through()
                .map(Control::kind)
                .fold(snapshot_kind.max(self.purged_kind), u8::max),
            configured: snapshot.is_some_and(|s| s.state.miner_config.is_some())
                || through().any(|c| matches!(c, Control::MinerConfig(_))),
        }
    }

    /// The id blocks after the entry at `mined` that a replica would apply,
    /// over `snapshot`'s latest: those a flusher that mined through it has
    /// not reached.
    pub(super) fn blocks_after(&self, snapshot: Option<&GroupSnapshot>, mined: u64) -> u32 {
        let start = Ahead::starting(snapshot.and_then(|s| s.state.id_block));
        let (_, after) = self.controls.range(first_after(snapshot)..).fold(
            (start, 0_u32),
            |(ahead, after), (&index, control)| match *control {
                Control::IdBlock {
                    after: from,
                    through,
                } => {
                    let next = ahead.then(IdBlock::new(from, through));
                    let applied = next.blocks > ahead.blocks && index > mined;
                    (next, after + u32::from(applied))
                }
                Control::FlusherAssignment(_)
                | Control::Checkpoint { .. }
                | Control::MinerConfig(_)
                | Control::Published(_)
                | Control::Erasure(_) => (ahead, after),
            },
        );
        after
    }

    /// The highest cut a checkpoint entry after `snapshot` proposes.
    pub(super) fn proposed_after(&self, snapshot: Option<&GroupSnapshot>) -> Option<RaftLogId> {
        self.controls
            .range(first_after(snapshot)..)
            .filter_map(|(_, c)| match *c {
                Control::Checkpoint { cut, .. } => Some(cut),
                Control::FlusherAssignment(_)
                | Control::IdBlock { .. }
                | Control::MinerConfig(_)
                | Control::Published(_)
                | Control::Erasure(_) => None,
            })
            .max()
    }
}

/// The index of the first entry after `snapshot`.
fn first_after(snapshot: Option<&GroupSnapshot>) -> u64 {
    snapshot
        .and_then(|s| s.meta.last_log_id)
        .map_or(0, |last| last.index + 1)
}

/// What the control entries of a log, committed or not, say (§6.5).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LogControls {
    /// The highest control kind the log holds, `0` with none.
    pub highest_kind: u8,
    /// The index of the first entry of `highest_kind`, the newest entry of
    /// a new kind, unless it was purged (and so committed).
    pub introduced: Option<u64>,
    /// The replica the newest flusher assignment names.
    pub flusher: Option<NodeId>,
    /// The miner configuration in force: the newest in the log after the
    /// snapshot or, when it holds none, the snapshot's.
    pub miner_config: Option<MinerConfigV1>,
}
