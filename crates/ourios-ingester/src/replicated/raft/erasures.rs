//! The leader's side of `Erase` (RFC 0065 §6.8): it appends a compactor's
//! erasure entry only while it hosts and leads the group, the tenant routes
//! to the group, the request is pending in its rows phase with the entry's
//! write time, and every member reads the erasure kind. It shares each
//! group's lock and kind gate with `Propose`, so an erasure and a proposal
//! never interleave their checks and append.

use std::sync::Arc;

use ourios_parquet::Store;
use ourios_wal::{Control, Erasure};

use super::flusher::Gate;
use super::proposals::{Hosted, Proposals, Unwritten};
use super::transport::erase::{EraseTarget, Erasing, ErasingFuture, Refusal};
use super::types::LogId;
use crate::compactor::{ErasurePhase, pending_erasure};
use crate::replicated::layout::VotingLayout;

/// A node's groups, as `Erase` reaches them.
pub struct Erasures {
    proposals: Arc<Proposals>,
    checks: Arc<Checks>,
}

/// What checks 4 and 5 read.
struct Checks {
    /// Which group each tenant routes to (§6.1).
    layout: VotingLayout,
    /// Where the requests' markers are (RFC 0047 §3.6).
    store: Store,
}

impl Erasures {
    /// Erase through `proposals`' groups, routing by `layout` and reading
    /// the markers in `store`.
    #[must_use]
    pub fn new(proposals: Arc<Proposals>, layout: VotingLayout, store: Store) -> Self {
        Self {
            proposals,
            checks: Arc::new(Checks { layout, store }),
        }
    }
}

impl EraseTarget for Erasures {
    fn erase(&self, erasing: Erasing) -> ErasingFuture {
        let hosted = self.proposals.hosted(erasing.group);
        let checks = Arc::clone(&self.checks);
        Box::pin(async move {
            let Some(hosted) = hosted else {
                return Err(Refusal::NotHosted);
            };
            erase(&hosted, &checks, erasing).await
        })
    }
}

/// Checks 2 to 6 in order, then the append, under the group's lock.
async fn erase(hosted: &Hosted, checks: &Checks, erasing: Erasing) -> Result<LogId, Refusal> {
    let _one = hosted.one().await;
    leads(hosted)?;
    let erasure = erasing.erasure.map_err(Refusal::Malformed)?;
    if checks.layout.group_of(&erasure.tenant) != erasing.group {
        return Err(Refusal::WrongGroup);
    }
    pending(&checks.store, &erasure).await?;
    if Erasure::KIND <= hosted.highest_kind() {
        return write(hosted, erasure).await;
    }
    let _changing = hosted.hold_kinds().await;
    match hosted.gate(Erasure::KIND).await {
        Gate::Reads => {}
        // A node deposed while it waited answers with the leader it knows.
        Gate::Held(_) => return leads(hosted).and(Err(Refusal::KindUnsupported)),
        Gate::Deposed => return leads(hosted).and(Err(Refusal::NotLeader { leader: None })),
    }
    // The gate's round awaited the members: check the leadership again.
    leads(hosted)?;
    write(hosted, erasure).await
}

/// Check 2.
fn leads(hosted: &Hosted) -> Result<(), Refusal> {
    hosted
        .leader()
        .map_err(|leader| Refusal::NotLeader { leader })
}

/// Check 5: the request's marker is in the store, in its rows phase, with
/// the entry's `request` as its write time.
async fn pending(store: &Store, erasure: &Erasure) -> Result<(), Refusal> {
    let (store, tenant, value) = (store.clone(), erasure.tenant.clone(), erasure.value.clone());
    let read = tokio::task::spawn_blocking(move || pending_erasure(&store, &tenant, &value))
        .await
        .map_err(|e| Refusal::StoreUnavailable(e.to_string()))?;
    match read {
        Ok(Some(request))
            if request.phase == ErasurePhase::Rows
                && request.requested_at_unix_nanos == erasure.request =>
        {
            Ok(())
        }
        Ok(_) => Err(Refusal::NotPending),
        Err(e) => Err(Refusal::StoreUnavailable(e.to_string())),
    }
}

async fn write(hosted: &Hosted, erasure: Erasure) -> Result<LogId, Refusal> {
    match hosted.write(Control::Erasure(erasure)).await {
        Ok(log_id) => Ok(log_id),
        Err(Unwritten::NotLeader(leader)) => Err(Refusal::NotLeader { leader }),
        Err(Unwritten::Failed(why)) => Err(Refusal::Failed(why)),
    }
}
