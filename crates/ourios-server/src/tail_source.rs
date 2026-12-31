//! The querier's tail (RFC 0065 §6.7): the replicated WAL's tail reader as
//! the querier's [`TailSource`], and, for a querier without one, the check
//! that the store holds no replicated WAL (§3.8).

use std::time::Duration;

use ourios_core::tenant::TenantId;
use ourios_ingester::replicated::layout::{LAYOUT_KEY, holds_layout};
use ourios_ingester::replicated::raft::tailing::READ_PATIENCE;
use ourios_ingester::replicated::raft::transport::Peers;
use ourios_ingester::replicated::tail_client::{self, TailFailure, TailReader};
use ourios_parquet::{Store, StoreError};
use ourios_querier::tail::{
    Cuts, GroupCut, NoTailCheck, TailError, TailFuture, TailRead, TailSource, TailTemplate,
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
            let cuts = self
                .0
                .cuts(tenant.as_str())
                .await
                .map_err(|f| failure(&f))?;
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
                .map_err(|f| failure(&f))?;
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

/// The check of a querier without `querier.tail`: its store holds no
/// replicated WAL layout, read again before every query (RFC 0065 §3.8).
#[derive(Debug)]
pub struct NoReplicatedLayout(Store);

impl NoReplicatedLayout {
    #[must_use]
    pub fn new(store: Store) -> Self {
        Self(store)
    }

    /// The start's check.
    ///
    /// # Errors
    ///
    /// A store holding a replicated layout, naming the missing
    /// `querier.tail`, or a layout read the store refuses or fails.
    pub async fn at_start(&self) -> Result<(), String> {
        match layout_absent(listed(&self.0).await) {
            Ok(()) => Ok(()),
            Err(Layout::Present) => Err(format!(
                "the store holds a replicated WAL ({LAYOUT_KEY}), and querier.tail is not \
                 set: without it, queries would miss acknowledged records not yet published \
                 (RFC 0065 §3.8)"
            )),
            Err(Layout::Unreadable(e)) => Err(format!("querier: look for {LAYOUT_KEY}: {e}")),
        }
    }
}

impl NoTailCheck for NoReplicatedLayout {
    fn check(&self) -> TailFuture<'_, ()> {
        Box::pin(async move {
            layout_absent(listed(&self.0).await).map_err(|layout| match layout {
                Layout::Present => TailError::NotConfigured,
                Layout::Unreadable(_) => TailError::LayoutUnavailable,
            })
        })
    }
}

/// Why a store's replicated layout is not absent.
#[derive(Debug)]
enum Layout {
    Present,
    /// The read failed, as a denied one does: never read as an absence.
    Unreadable(StoreError),
}

/// Whether `store` holds the replicated layout, by the listing
/// [`holds_layout`] makes, off the runtime's workers.
async fn listed(store: &Store) -> Result<bool, StoreError> {
    let store = store.clone();
    tokio::task::spawn_blocking(move || holds_layout(&store))
        .await
        .unwrap_or_else(|e| Err(StoreError::Config(format!("layout listing: {e}"))))
}

fn layout_absent(listed: Result<bool, StoreError>) -> Result<(), Layout> {
    match listed {
        Ok(false) => Ok(()),
        Ok(true) => Err(Layout::Present),
        Err(e) => Err(Layout::Unreadable(e)),
    }
}

#[cfg(test)]
fn absent(read: Result<Vec<u8>, StoreError>) -> Result<(), Layout> {
    match read {
        Ok(_) => Err(Layout::Present),
        Err(e) if e.is_not_found() => Ok(()),
        Err(e) => Err(Layout::Unreadable(e)),
    }
}

/// The querier's error for a tail failure. It carries only the group, so
/// no peer address or store detail reaches a client (H6).
fn failure(failure: &TailFailure) -> TailError {
    match failure {
        &TailFailure::TooOld { group } => TailError::TooOld { group },
        &TailFailure::Unavailable {
            group: Some(group), ..
        } => TailError::Unavailable { group },
        TailFailure::Unavailable { group: None, .. } => TailError::LayoutUnavailable,
    }
}

#[cfg(test)]
mod tests {
    use ourios_ingester::replicated::layout::{LAYOUT_KEY, VotingLayout};
    use ourios_ingester::replicated::tail_client::TailFailure;
    use ourios_parquet::{Store, StoreError};
    use ourios_querier::tail::{NoTailCheck as _, TailError};

    use super::{Layout, NoReplicatedLayout, absent, failure, layout_absent};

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
            assert_eq!(failure(&from), to);
        }
    }

    fn layout() -> Vec<u8> {
        let groups = std::num::NonZeroU32::new(1).expect("one");
        VotingLayout::new(["v1", "v2", "v3"], groups, 3)
            .encode()
            .expect("encode")
    }

    /// RFC 0065 §3.8: the check passes while the store holds no replicated
    /// layout, and once one is written it fails the next query, with no
    /// absence cached; the start is refused naming `querier.tail`.
    #[tokio::test]
    async fn the_check_sees_a_layout_written_after_it_passed() {
        let store = Store::in_memory();
        let check = NoReplicatedLayout::new(store.clone());
        assert_eq!(check.check().await, Ok(()));
        check
            .at_start()
            .await
            .expect("no layout: the start goes on");

        store.put(LAYOUT_KEY, layout()).await.expect("layout");

        assert_eq!(check.check().await, Err(TailError::NotConfigured));
        let refusal = check.at_start().await.expect_err("refused");
        assert!(refusal.contains("querier.tail"), "{refusal}");
    }

    /// A layout read the store refuses or fails is an error, never an
    /// absent layout.
    #[test]
    #[ignore = "superseded: the layout is found by listing, not reading (#1514); see \
                a_failed_layout_listing_is_not_an_absence"]
    fn a_failed_layout_read_is_not_an_absence() {
        let denied = StoreError::Config("access denied".to_owned());
        assert!(matches!(absent(Err(denied)), Err(Layout::Unreadable(_))));
        assert!(matches!(absent(Ok(Vec::new())), Err(Layout::Present)));
    }

    /// A layout listing the store refuses or fails is an error, never an
    /// absent layout; a listing that finds it is a present one.
    #[test]
    fn a_failed_layout_listing_is_not_an_absence() {
        let denied = StoreError::Config("access denied".to_owned());
        assert!(matches!(
            layout_absent(Err(denied)),
            Err(Layout::Unreadable(_))
        ));
        assert!(matches!(layout_absent(Ok(true)), Err(Layout::Present)));
        assert!(matches!(layout_absent(Ok(false)), Ok(())));
    }
}
