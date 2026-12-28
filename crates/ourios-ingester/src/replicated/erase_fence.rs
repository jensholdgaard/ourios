//! A compactor's erasure entries on a replicated WAL (RFC 0065 §6.7): the
//! sweep's fence around each request's rewrite. It proposes the request's
//! erasure entry with `Erase` to the leader of the group its tenant routes
//! to, trying the group's voters in the layout's order and following the
//! leader hint a voter answers with; an unanswered or unknown voter is
//! passed over, as `Forward` passes one over (§6.8).

use std::time::Duration;

use ourios_parquet::Store;
use ourios_wal::Erasure;
use tokio::runtime::Handle;

use super::layout::{LAYOUT_KEY, VotingLayout};
use super::raft::transport::Peers;
use super::raft::transport::erase::{EraseRequest, Outcome};
use crate::compactor::ErasureRequest;

/// Where a compactor's erasure entries go, and what they name.
pub struct EraseFence {
    peers: Peers,
    store: Store,
    /// The promoted column the compactor erases by, which the entries name.
    column: String,
    commit_timeout: Duration,
    runtime: Handle,
}

impl EraseFence {
    /// Propose through `peers`, reading the layout from `store`, entries
    /// naming `column`; each call bounded by `commit_timeout`, run on
    /// `runtime` from the sweep's blocking thread.
    #[must_use]
    pub fn new(
        peers: Peers,
        store: Store,
        column: String,
        (commit_timeout, runtime): (Duration, Handle),
    ) -> Self {
        Self {
            peers,
            store,
            column,
            commit_timeout,
            runtime,
        }
    }

    /// Commit `request`'s erasure entry in the group its tenant routes to,
    /// or why it did not. Called from the sweep's blocking thread.
    ///
    /// # Errors
    ///
    /// Why no voter confirmed the entry: the layout could not be read, a
    /// leader refused it, or every voter was passed over.
    pub fn fence(&self, request: &ErasureRequest) -> Result<(), String> {
        let layout = self.layout()?;
        let group = layout.group_of(&request.tenant);
        let voters: Vec<String> = layout
            .voters(group)
            .into_iter()
            .map(str::to_owned)
            .collect();
        let erasure = Erasure {
            request: request.requested_at_unix_nanos,
            tenant: request.tenant.clone(),
            column: self.column.clone(),
            value: request.conversation_id.clone(),
        };
        self.runtime
            .block_on(self.propose(group, &voters, &erasure))
    }

    fn layout(&self) -> Result<VotingLayout, String> {
        let bytes = self
            .store
            .get_blocking_opt(LAYOUT_KEY)
            .map_err(|e| format!("{LAYOUT_KEY} could not be read: {e}"))?
            .ok_or_else(|| format!("{LAYOUT_KEY} is not in the store"))?;
        VotingLayout::decode(&bytes).map_err(|e| e.to_string())
    }

    /// Try `voters` in order, following a leader hint, at most twice as
    /// many calls as there are voters.
    async fn propose(
        &self,
        group: u32,
        voters: &[String],
        erasure: &Erasure,
    ) -> Result<(), String> {
        let mut passed: Vec<String> = Vec::new();
        let mut hinted: Option<String> = None;
        let mut last = String::from("the group has no voter");
        for _ in 0..2 * voters.len() {
            let Some(target) = next(voters, hinted.take(), &passed) else {
                break;
            };
            let request = EraseRequest::of(group, erasure.clone());
            match self
                .peers
                .erase(&target, request, self.commit_timeout)
                .await
            {
                Outcome::Accepted { .. } => return Ok(()),
                Outcome::NotLeader { leader } => {
                    hinted = leader;
                    "not the leader".clone_into(&mut last);
                    passed.push(target);
                }
                Outcome::NotHosted => {
                    last = format!("{target} does not host the group");
                    passed.push(target);
                }
                Outcome::Unreached(why) | Outcome::Uncertain(why) => {
                    last = format!("{target}: {why}");
                    passed.push(target);
                }
                refused => return Err(format!("group {group}'s leader refused it: {refused:?}")),
            }
        }
        Err(format!("no voter of group {group} confirmed it: {last}"))
    }
}

/// The next voter to try: the hinted one if it is a voter not yet passed
/// over, else the first voter not yet passed over.
fn next(voters: &[String], hinted: Option<String>, passed: &[String]) -> Option<String> {
    let fresh = |candidate: &str| !passed.iter().any(|p| p == candidate);
    hinted
        .filter(|node| voters.contains(node) && fresh(node))
        .or_else(|| voters.iter().find(|v| fresh(v)).cloned())
}
