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
use std::sync::Arc;

use crate::compactor::{ErasureRequest, SharedErasureFence};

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

/// The fence of a compactor without `compaction.wal` (RFC 0065 §3.8): on
/// a store that holds a replicated WAL's layout every erasure stays
/// pending, its error naming the missing section, since the rewrite alone
/// does not stop a tail replica serving the rows; on any other store it
/// holds.
#[must_use]
pub fn unconfigured(store: Store) -> SharedErasureFence {
    Arc::new(move |_: &ErasureRequest| match holds_layout(&store) {
        Ok(false) => Ok(()),
        Ok(true) => Err(format!(
            "the store holds a replicated WAL ({LAYOUT_KEY}), and compaction.wal is not \
             configured: without erasure entries its tail replicas keep serving the rows"
        )),
        Err(e) => Err(format!("{LAYOUT_KEY} could not be read: {e}")),
    })
}

/// Whether `store` holds the voting layout, found by listing the objects
/// directly beside it rather than by reading it: S3 tells a caller a key is
/// absent only if it may list it, and a listing grant can be scoped to this
/// one directory with `s3:prefix`, where a read carries no prefix to scope.
fn holds_layout(store: &Store) -> Result<bool, ourios_parquet::StoreError> {
    let parent = LAYOUT_KEY.rsplit_once('/').map(|(parent, _)| parent);
    Ok(store
        .list_delimited_blocking(parent)?
        .objects
        .iter()
        .any(|(key, _)| key == LAYOUT_KEY))
}

/// The next voter to try: the hinted one if it is a voter not yet passed
/// over, else the first voter not yet passed over.
fn next(voters: &[String], hinted: Option<String>, passed: &[String]) -> Option<String> {
    let fresh = |candidate: &str| !passed.iter().any(|p| p == candidate);
    hinted
        .filter(|node| voters.contains(node) && fresh(node))
        .or_else(|| voters.iter().find(|v| fresh(v)).cloned())
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use ourios_parquet::Store;

    use super::unconfigured;
    use crate::compactor::{ErasurePhase, ErasureRequest};
    use crate::replicated::layout::{LAYOUT_KEY, VotingLayout};

    fn request() -> ErasureRequest {
        ErasureRequest {
            tenant: "acme".to_owned(),
            conversation_id: "c-1".to_owned(),
            marker: "erasure/tenant_id=acme/conversation=c-1".to_owned(),
            phase: ErasurePhase::Rows,
            requested_at_unix_nanos: 1,
        }
    }

    /// RFC 0065 §3.8: without `compaction.wal`, an erasure on a store that
    /// holds a replicated WAL stays pending, naming the missing section; on
    /// a store without one, the fence holds.
    #[test]
    fn without_compaction_wal_only_a_replicated_store_holds_erasures_back() {
        let store = Store::in_memory();
        let fence = unconfigured(store.clone());
        assert_eq!(fence(&request()), Ok(()), "no replicated WAL");
        store
            .put_blocking(&format!("{LAYOUT_KEY}.tmp"), b"{}".to_vec())
            .expect("a neighbour");
        assert_eq!(
            fence(&request()),
            Ok(()),
            "only the layout's own key counts"
        );

        let layout = VotingLayout::new(["n0"], NonZeroU32::new(1).expect("one"), 1);
        store
            .put_blocking(LAYOUT_KEY, layout.encode().expect("encode"))
            .expect("layout");
        let held = fence(&request());
        assert!(
            held.as_ref()
                .is_err_and(|why| why.contains("compaction.wal")),
            "{held:?}"
        );
    }
}
