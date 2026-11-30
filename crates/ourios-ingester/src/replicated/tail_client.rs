//! A querier's read of a tenant's tail (RFC 0065 §3.8, §6.7): the
//! acknowledged rows not yet in the object store, read from the group's
//! tail replicas.
//!
//! The querier takes the voting layout from the store's `cluster.json`, a
//! group's log id from its `formed.json` and the group's cut from that
//! log's `checkpoint.json`. It keeps the layout and the log ids once read,
//! since both are fixed for a log's life. A group's tail replicas are the
//! configured tail peers that host it. The reader starts each read at the
//! next peer in turn of the group's rendezvous order, so reads spread
//! across the hosts. A peer that answers that it does not host the group
//! is asked last for the group's next reads, and the next one is asked
//! instead.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use ourios_parquet::Store;

use super::layout::{LAYOUT_KEY, VotingLayout};
use super::placement::place;
use super::raft::bundle::pointer;
use super::raft::formation::{Formation, formed_key};
use super::raft::transport::Peers;
use super::raft::transport::tail::{
    Outcome, ScanQuery, TailPoint, TailQuery, TemplateDefinition, WirePosition,
};

/// A group's checkpoint cut: every row below it is in the object store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GroupCut {
    pub group: u32,
    pub cut: u64,
}

/// A tenant's tail, read at or above its groups' cuts.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TenantTail {
    /// Keys of the tenant's files published above the cuts.
    pub published: Vec<String>,
    /// The unpublished rows, each page an Arrow IPC stream.
    pub pages: Vec<Vec<u8>>,
    /// The definitions of the templates the rows reference.
    pub templates: Vec<TemplateDefinition>,
}

/// Why a tail could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TailFailure {
    /// A cut is below the oldest row the group's tail keeps: read the cuts
    /// and the listing again.
    TooOld { group: u32 },
    /// The group's tail cannot be read; `None` when the layout itself could
    /// not be read, so no group is known.
    Unavailable { group: Option<u32>, reason: String },
}

/// Reads tenants' tails over the peer protocol.
pub struct TailReader {
    store: Store,
    peers: Peers,
    tail_peers: Vec<String>,
    patience: Duration,
    kept: Mutex<Kept>,
}

/// How many of a group's reads a peer that answered it does not host the
/// group, or could not answer, is asked last for, before it is taken in
/// turn again: a tail-pool change (§3.8) can make it a host, and a failed
/// peer can recover. A starting value; a peer asked in turn that still
/// cannot serve the group costs one call.
const ABSENT_FOR_READS: u32 = 16;

/// What the reader keeps between reads.
#[derive(Default)]
struct Kept {
    layout: Option<VotingLayout>,
    logs: HashMap<u32, u32>,
    /// Per group, where its next read starts and the tail peers asked last.
    groups: HashMap<u32, Rotation>,
}

/// A tail peer and its place in a group's rendezvous order.
type Ranked<'a> = (usize, &'a str);

/// One group's place in its rendezvous order, and the peers that answered
/// they do not host it, each with the reads left before it is in turn again.
#[derive(Default)]
struct Rotation {
    /// The peer whose turn the group's latest read took: the next read
    /// starts after it.
    last: Option<String>,
    absent: HashMap<String, u32>,
}

impl TailReader {
    /// A reader of the store's replicated tails through `peers`, whose
    /// addresses name every id in `tail_peers`, each call answered within
    /// `patience`.
    #[must_use]
    pub fn new(store: Store, peers: Peers, tail_peers: Vec<String>, patience: Duration) -> Self {
        Self {
            store,
            peers,
            tail_peers,
            patience,
            kept: Mutex::default(),
        }
    }

    /// The cut of the group `tenant` is in (§6.7 step 1). None when the
    /// store holds no layout yet or the group has not formed: nothing of
    /// it is replicated.
    ///
    /// # Errors
    ///
    /// [`TailFailure::Unavailable`] when the layout, the group's formation
    /// or its checkpoint cannot be read.
    pub async fn cuts(&self, tenant: &str) -> Result<Vec<GroupCut>, TailFailure> {
        let Some(layout) = self.layout().await? else {
            return Ok(Vec::new());
        };
        let group = layout.group_of(tenant);
        let Some(log) = self.log(&layout, group).await? else {
            return Ok(Vec::new());
        };
        let cut = self.checkpoint(group, log).await?;
        Ok(vec![GroupCut { group, cut }])
    }

    /// `tenant`'s tail at or above `cuts`, in the time range `window`
    /// (inclusive start, exclusive end, Unix nanoseconds) (§6.7 step 3).
    ///
    /// # Errors
    ///
    /// [`TailFailure::TooOld`] when a cut is below a group's tail;
    /// [`TailFailure::Unavailable`] when no tail peer hosting a group
    /// answers.
    pub async fn read(
        &self,
        tenant: &str,
        cuts: &[GroupCut],
        window: Option<(u64, u64)>,
    ) -> Result<TenantTail, TailFailure> {
        let mut tail = TenantTail::default();
        for &cut in cuts {
            let group = self.read_group(tenant, cut, window).await?;
            tail.published.extend(group.published);
            tail.pages.extend(group.pages);
            tail.templates.extend(group.templates);
        }
        Ok(tail)
    }

    async fn read_group(
        &self,
        tenant: &str,
        cut: GroupCut,
        window: Option<(u64, u64)>,
    ) -> Result<TenantTail, TailFailure> {
        let mut reason = "no tail peer hosts the group".to_owned();
        let wanted = Wanted {
            tenant,
            cut,
            window,
        };
        for peer in self.candidates(cut.group) {
            match self.read_from(&peer, wanted).await {
                Ok(tail) => {
                    self.found(cut.group, &peer);
                    return Ok(tail);
                }
                Err(Asked::TooOld) => return Err(TailFailure::TooOld { group: cut.group }),
                Err(Asked::NotHosted) => self.lost(cut.group, &peer),
                Err(Asked::Failed(why)) => {
                    // A peer that cannot answer is asked last too, so
                    // reads spread across the peers that do.
                    self.lost(cut.group, &peer);
                    reason = format!("{peer}: {why}");
                }
            }
        }
        Err(TailFailure::Unavailable {
            group: Some(cut.group),
            reason,
        })
    }

    /// The read point from `peer`, then every page of rows as of it.
    async fn read_from(&self, peer: &str, wanted: Wanted<'_>) -> Result<TenantTail, Asked> {
        let Wanted {
            tenant,
            cut,
            window,
        } = wanted;
        let query = TailQuery {
            group: cut.group,
            tenant: tenant.to_owned(),
            from: cut.cut,
        };
        let point: TailPoint = asked(self.peers.tail(peer, query, self.patience).await)?;
        let mut tail = TenantTail {
            published: point.published,
            ..TenantTail::default()
        };
        let mut after: Option<WirePosition> = None;
        loop {
            let query = ScanQuery {
                group: cut.group,
                tenant: tenant.to_owned(),
                from: cut.cut,
                read: point.read,
                range: window,
                after,
            };
            let page = asked(self.peers.tail(peer, query, self.patience).await)?;
            if !page.rows.is_empty() {
                tail.pages.push(page.rows);
            }
            tail.templates.extend(page.templates);
            match page.next {
                Some(next) => after = Some(next),
                None => return Ok(tail),
            }
        }
    }

    /// The peers to ask for `group`, in its rendezvous order started after
    /// the peer whose turn the latest read took, the peers asked last at the
    /// end. The turn is taken here, as the read starts, so reads in flight
    /// together start at different hosts; following a peer rather than a
    /// count keeps the hosts' shares even while demotions come and go
    /// (#1438).
    fn candidates(&self, group: u32) -> Vec<String> {
        let mut kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
        let rotation = kept.groups.entry(group).or_default();
        rotation.absent.retain(|_, reads| {
            *reads = reads.saturating_sub(1);
            *reads > 0
        });
        let ranked = place(
            group,
            self.tail_peers.iter().map(String::as_str),
            self.tail_peers.len(),
        );
        let served = rotation
            .last
            .as_deref()
            .and_then(|last| ranked.iter().position(|peer| *peer == last));
        let (mut hosting, demoted): (Vec<Ranked<'_>>, Vec<Ranked<'_>>) = ranked
            .into_iter()
            .enumerate()
            .partition(|(_, peer)| !rotation.absent.contains_key(*peer));
        if let Some(served) = served {
            let start = hosting
                .iter()
                .position(|(rank, _)| *rank > served)
                .unwrap_or(0);
            hosting.rotate_left(start);
        }
        if let Some((_, first)) = hosting.first() {
            rotation.last = Some((*first).to_owned());
        }
        hosting
            .into_iter()
            .chain(demoted)
            .map(|(_, peer)| peer.to_owned())
            .collect()
    }

    fn found(&self, group: u32, peer: &str) {
        let mut kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
        let rotation = kept.groups.entry(group).or_default();
        rotation.absent.remove(peer);
    }

    /// `peer` is asked last for the group's next reads. A turn it held
    /// passes to the next hosting peer, which this read asks instead, so
    /// that peer is not given the next read as well.
    fn lost(&self, group: u32, peer: &str) {
        let mut kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
        let rotation = kept.groups.entry(group).or_default();
        rotation.absent.insert(peer.to_owned(), ABSENT_FOR_READS);
        if rotation.last.as_deref() != Some(peer) {
            return;
        }
        let ranked = place(
            group,
            self.tail_peers.iter().map(String::as_str),
            self.tail_peers.len(),
        );
        let after = ranked.iter().position(|p| *p == peer).map_or(0, |i| i + 1);
        rotation.last = ranked[after..]
            .iter()
            .chain(&ranked[..after])
            .find(|p| !rotation.absent.contains_key(**p))
            .map(|p| (*p).to_owned());
    }

    /// The voting layout, read once and kept; `None` while the store holds
    /// none.
    async fn layout(&self) -> Result<Option<VotingLayout>, TailFailure> {
        if let Some(layout) = self.kept_layout() {
            return Ok(Some(layout));
        }
        let Some(bytes) = self.read_opt(LAYOUT_KEY, None).await? else {
            return Ok(None);
        };
        let layout = VotingLayout::decode(&bytes).map_err(|e| TailFailure::Unavailable {
            group: None,
            reason: format!("{LAYOUT_KEY}: {e}"),
        })?;
        let mut kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
        kept.layout = Some(layout.clone());
        Ok(Some(layout))
    }

    fn kept_layout(&self) -> Option<VotingLayout> {
        let kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
        kept.layout.clone()
    }

    /// `group`'s log id, read once from its formation and kept; `None` while
    /// the group has not formed.
    async fn log(&self, layout: &VotingLayout, group: u32) -> Result<Option<u32>, TailFailure> {
        let kept = self
            .kept
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .logs
            .get(&group)
            .copied();
        if let Some(log) = kept {
            return Ok(Some(log));
        }
        let key = formed_key(group);
        let Some(bytes) = self.read_opt(&key, Some(group)).await? else {
            return Ok(None);
        };
        let voters = layout.voters(group);
        let formation =
            Formation::decode(&bytes, group, &voters).map_err(|e| TailFailure::Unavailable {
                group: Some(group),
                reason: format!("{key}: {e}"),
            })?;
        let log = formation.log();
        self.kept
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .logs
            .insert(group, log);
        Ok(Some(log))
    }

    /// The seq of `log`'s checkpoint cut; `0` before its first checkpoint.
    async fn checkpoint(&self, group: u32, log: u32) -> Result<u64, TailFailure> {
        let key = pointer::key(log);
        let Some(bytes) = self.read_opt(&key, Some(group)).await? else {
            return Ok(0);
        };
        pointer::decode(&bytes, log)
            .map(|cut| cut.seq)
            .map_err(|e| TailFailure::Unavailable {
                group: Some(group),
                reason: format!("{key}: {e:?}"),
            })
    }

    /// The object at `key`, `None` when the store holds none; any other
    /// failure, a denied read included, is an error, never an absence.
    async fn read_opt(
        &self,
        key: &str,
        group: Option<u32>,
    ) -> Result<Option<Vec<u8>>, TailFailure> {
        match self.store.get(key).await {
            Ok(bytes) => Ok(Some(bytes)),
            Err(e) if e.is_not_found() => Ok(None),
            Err(e) => Err(TailFailure::Unavailable {
                group,
                reason: format!("{key}: {e}"),
            }),
        }
    }
}

/// What one group's read asks a tail peer for.
#[derive(Clone, Copy)]
struct Wanted<'a> {
    tenant: &'a str,
    cut: GroupCut,
    window: Option<(u64, u64)>,
}

/// How one tail peer answered.
enum Asked {
    TooOld,
    NotHosted,
    Failed(String),
}

fn asked<T>(outcome: Outcome<T>) -> Result<T, Asked> {
    match outcome {
        Outcome::Answered(answer) => Ok(answer),
        Outcome::TooOld { .. } => Err(Asked::TooOld),
        Outcome::NotHosted => Err(Asked::NotHosted),
        Outcome::Denied => Err(Asked::Failed(
            "the tail peer refused this querier's certificate".to_owned(),
        )),
        Outcome::Unavailable(why) | Outcome::Unreached(why) => Err(Asked::Failed(why)),
    }
}

#[cfg(test)]
mod tests;
