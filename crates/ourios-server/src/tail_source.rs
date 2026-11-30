//! The querier's tail (RFC 0065 §6.7): the replicated WAL's tail reader as
//! the querier's [`TailSource`].

use std::time::Duration;

use ourios_core::tenant::TenantId;
use ourios_ingester::replicated::raft::tailing::READ_PATIENCE;
use ourios_ingester::replicated::raft::transport::Peers;
use ourios_ingester::replicated::tail_client::{self, TailFailure, TailReader};
use ourios_parquet::Store;
use ourios_querier::tail::{
    Cuts, GroupCut, TailError, TailFuture, TailRead, TailSource, TailTemplate,
};
use ourios_serving::tls::TlsSettings;

use crate::config::wal::QuerierTail;

/// How long one tail call waits: a tail replica waits up to its
/// [`READ_PATIENCE`] for a read point, so a call allows it that and a second
/// more for the answer to arrive.
const CALL_PATIENCE: Duration = Duration::from_secs(READ_PATIENCE.as_secs() + 1);

/// A tenant's tail, read from the replicated WAL's tail replicas.
pub struct ReplicatedTail(TailReader);

impl ReplicatedTail {
    /// The tail of `store`'s replicated layout, read from `config`'s tail
    /// pool with its client certificate.
    ///
    /// # Errors
    ///
    /// A client certificate or CA that cannot be loaded, naming
    /// `querier.tail.tls`.
    pub fn new(store: Store, config: &QuerierTail) -> Result<Self, String> {
        let peers = client(&config.tls)?.with_addresses(
            config
                .tail_peers
                .iter()
                .map(|peer| (peer.id.clone(), format!("{}:{}", peer.host, peer.port))),
        );
        let ids = config
            .tail_peers
            .iter()
            .map(|peer| peer.id.clone())
            .collect();
        Ok(Self(TailReader::new(store, peers, ids, CALL_PATIENCE)))
    }
}

fn client(tls: &TlsSettings) -> Result<Peers, String> {
    Peers::mutual_tls(tls).map_err(|e| format!("querier.tail.tls: {e}"))
}

impl std::fmt::Debug for ReplicatedTail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ReplicatedTail")
    }
}

impl TailSource for ReplicatedTail {
    fn cuts<'a>(&'a self, tenant: &'a TenantId) -> TailFuture<'a, Cuts> {
        Box::pin(async move {
            let cuts = self.0.cuts(tenant.as_str()).await.map_err(failure)?;
            Ok(Cuts(
                cuts.into_iter()
                    .map(|cut| GroupCut {
                        group: cut.group,
                        cut: cut.cut,
                    })
                    .collect(),
            ))
        })
    }

    fn read<'a>(
        &'a self,
        tenant: &'a TenantId,
        cuts: &'a Cuts,
        window: Option<(u64, u64)>,
    ) -> TailFuture<'a, TailRead> {
        Box::pin(async move {
            let cuts: Vec<tail_client::GroupCut> = cuts
                .0
                .iter()
                .map(|cut| tail_client::GroupCut {
                    group: cut.group,
                    cut: cut.cut,
                })
                .collect();
            let tail = self
                .0
                .read(tenant.as_str(), &cuts, window)
                .await
                .map_err(failure)?;
            Ok(TailRead {
                published: tail.published,
                pages: tail.pages,
                templates: tail
                    .templates
                    .into_iter()
                    .map(|definition| TailTemplate {
                        template_id: definition.template_id,
                        template_version: definition.template_version,
                        template: definition.template,
                    })
                    .collect(),
            })
        })
    }
}

/// The querier's error for a tail failure. The reason is logged here: the
/// query error carries only the group, so that no peer address or store
/// detail reaches a client (H6).
fn failure(failure: TailFailure) -> TailError {
    match failure {
        TailFailure::TooOld { group } => TailError::TooOld { group },
        TailFailure::Unavailable { group, reason } => {
            tracing::warn!(group, reason, "the replicated tail cannot be read");
            match group {
                Some(group) => TailError::Unavailable { group },
                None => TailError::LayoutUnavailable,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use ourios_ingester::replicated::tail_client::TailFailure;
    use ourios_querier::tail::TailError;

    use super::failure;

    /// Each tail failure keeps its meaning: a cut below the tail restarts
    /// the read, a group that cannot be read names the group, and a layout
    /// that cannot be read names none.
    #[test]
    fn tail_failures_map_onto_the_queriers() {
        let cases = [
            (
                TailFailure::TooOld { group: 3 },
                TailError::TooOld { group: 3 },
            ),
            (
                TailFailure::Unavailable {
                    group: Some(4),
                    reason: "t1: unreachable".to_owned(),
                },
                TailError::Unavailable { group: 4 },
            ),
            (
                TailFailure::Unavailable {
                    group: None,
                    reason: "denied".to_owned(),
                },
                TailError::LayoutUnavailable,
            ),
        ];
        for (from, to) in cases {
            assert_eq!(failure(from), to);
        }
    }
}
