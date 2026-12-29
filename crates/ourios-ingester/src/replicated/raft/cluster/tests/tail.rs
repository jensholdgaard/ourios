//! What a running tail replica serves of what it keeps (RFC 0065 §6.7):
//! its kept rows, and through its miner's task the definitions of every
//! template they reference.

use std::collections::BTreeSet;
use std::sync::Arc;

use ourios_core::record::{IngestPosition, MinedRecord};
use ourios_core::tenant::TenantId;
use ourios_parquet::ipc;
use ourios_parquet::record_batch::mined_records_to_batch;

use super::super::super::kept::Kept;
use super::super::super::mining::tests::{batch_at, block, corpus, time};
use super::super::super::reads::Reads;
use super::super::super::tailing::TailReads;
use super::super::super::telemetry::Meters;
use super::super::super::transport::tail::{
    Refusal, ScanQuery, TailPoint, TailQuery, TailTarget as _,
};
use super::super::Shape;
use super::mining::{commit_all, with_learners};
use super::publication::{LOG, formed_store, holding, publishing};
use super::read_index::{PATIENCE, reading};
use super::{Cluster, GROUP};

/// A tail replica that has mined through the group's last entry keeps the
/// tenant's rows, and defines every template version they use: a version
/// a later widening replaced included, which only its kept audit events
/// still bind.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_tail_replica_defines_every_template_its_kept_rows_use() {
    let (cluster, leader, _) = reading().await;
    let lines = corpus();
    let more: Vec<_> = (11..)
        .zip(lines[10..].chunks(5))
        .map(|(n, chunk)| batch_at(time(n), "acme", chunk))
        .collect();
    let last = commit_all(&cluster, leader, &more).await;
    let tail = &cluster.node(3).host;
    let mut through = tail.mined_through(GROUP).expect("a tail replica mines");
    tokio::time::timeout(PATIENCE, through.wait_for(|mined| *mined >= Some(last)))
        .await
        .expect("mined in time")
        .expect("still mining");
    let tenant = TenantId::new("acme");

    let wanted: BTreeSet<_> = tail
        .read_kept(GROUP, |kept| {
            kept.rows()
                .filter(|row| row.record.tenant_id == tenant)
                .map(|row| (row.record.template_id, row.record.template_version))
                .collect()
        })
        .expect("a tail replica keeps");
    let widened = wanted
        .iter()
        .any(|&(id, version)| wanted.contains(&(id, version + 1)));
    assert!(widened, "rows of a template before and after a widening");
    let defined = tail
        .definitions(GROUP, &tenant, wanted.clone())
        .await
        .expect("its miner answers");

    assert_eq!(defined.keys().copied().collect::<BTreeSet<_>>(), wanted);
    assert!(
        cluster.node(0).host.read_kept(GROUP, |_| ()).is_none(),
        "a voter keeps nothing"
    );
    cluster.shutdown().await;
}

/// A group of three voters and two tail replicas, its store formed under
/// [`LOG`] and no flusher assigned, so no checkpoint moves its tail; two
/// tenants' batches committed. The cluster and the last committed index.
async fn serving() -> (Cluster, u64) {
    let shape = Shape {
        publishing: vec![
            Arc::new(publishing(formed_store())),
            Arc::new(publishing(formed_store())),
        ],
        ..Shape::from((3, 2))
    };
    let (cluster, _mined) = Cluster::start_mining(shape, &[GROUP], |_| Meters::global()).await;
    for i in 0..5 {
        let host = &cluster.node(i).host;
        host.server()
            .serve_read_indexes(Arc::new(Reads::new(host)) as _);
    }
    let leader = with_learners(&cluster, 3..5).await;
    let mut entries = vec![block(0, 10_000)];
    let lines = corpus();
    entries.extend(lines[..40].chunks(5).enumerate().map(|(n, chunk)| {
        let tenant = if n % 2 == 0 { "acme" } else { "globex" };
        batch_at(time(n as u64 + 1), tenant, chunk)
    }));
    let last = commit_all(&cluster, leader, &entries).await;
    (cluster, last)
}

/// The rows `tail`'s replica keeps for `tenant`, as served: under [`LOG`].
fn kept_rows(cluster: &Cluster, tail: usize, tenant: &TenantId) -> Vec<MinedRecord> {
    let rows = |kept: &Kept| {
        kept.rows()
            .filter(|row| &row.record.tenant_id == tenant)
            .map(|row| MinedRecord {
                ingest_position: Some(IngestPosition {
                    group: LOG,
                    seq: row.position.seq,
                    index: row.position.index,
                }),
                ..row.record.clone()
            })
            .collect()
    };
    cluster
        .node(tail)
        .host
        .read_kept(GROUP, rows)
        .expect("kept")
}

fn acme_scan(
    read: u64,
    after: Option<super::super::super::transport::tail::WirePosition>,
) -> ScanQuery {
    ScanQuery {
        group: GROUP,
        tenant: "acme".to_owned(),
        from: 0,
        read,
        range: None,
        after,
    }
}

/// A page bound that holds a few of the corpus' rows: each page's stream
/// carries the record schema, about 6.5 KiB, as well as its rows.
const PAGE: usize = 8 * 1024;

/// RFC 0065 §6.7 on a running group: a tail replica fixes a confirmed
/// read point, then serves the tenant's unpublished rows at it a page at
/// a time, each row under the group's log id and each page with the
/// definitions of exactly the templates its rows reference.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_tail_replica_serves_a_tenants_rows_page_by_page() {
    let (cluster, last) = serving().await;
    let reads =
        TailReads::new(&cluster.node(4).host, cluster.peers().clone()).with_page_bytes(PAGE);
    let query = TailQuery {
        group: GROUP,
        tenant: "acme".to_owned(),
        from: 0,
    };

    let TailPoint {
        read, published, ..
    } = reads.tail(query).await.expect("a read point");
    assert!(read >= last, "{read} is behind {last}");
    assert!(published.is_empty(), "nothing published yet");

    let expected = kept_rows(&cluster, 4, &TenantId::new("acme"));
    assert!(!kept_rows(&cluster, 4, &TenantId::new("globex")).is_empty());
    let (mut after, mut offset, mut pages) = (None, 0, 0);
    loop {
        let page = reads.scan(acme_scan(read, after)).await.expect("a page");
        pages += 1;
        let batches = ipc::decode(&page.rows).expect("an arrow stream");
        let [batch] = &batches[..] else {
            panic!("one batch a page: {}", batches.len());
        };
        let rows = &expected[offset..offset + batch.num_rows()];
        assert!(!rows.is_empty(), "a page holds rows");
        assert_eq!(batch, &mined_records_to_batch(rows).expect("batch"));
        offset += rows.len();
        let referenced: BTreeSet<_> = rows
            .iter()
            .map(|r| (r.template_id, r.template_version))
            .collect();
        let defined: BTreeSet<_> = page
            .templates
            .iter()
            .map(|t| (t.template_id, t.template_version))
            .collect();
        assert_eq!(defined, referenced, "page {pages}");
        match page.next {
            Some(next) => after = Some(next),
            None => break,
        }
    }
    assert!(pages > 1, "{pages} page");
    assert_eq!(offset, expected.len(), "every row once");
    cluster.shutdown().await;
}

/// A voter mines nothing, so it serves no tail.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_voter_serves_no_tail() {
    let (cluster, _) = serving().await;
    let reads = TailReads::new(&cluster.node(0).host, cluster.peers().clone());
    let query = TailQuery {
        group: GROUP,
        tenant: "acme".to_owned(),
        from: 0,
    };
    assert_eq!(reads.tail(query).await, Err(Refusal::NotHosted));
    cluster.shutdown().await;
}

/// The `(seq, index)` positions of acme's rows `reads` serves at `read`,
/// over every page, in the order served.
async fn scanned(reads: &TailReads, read: u64) -> Vec<(u64, u32)> {
    use ourios_parquet::reader::{ShapeValidation, batch_to_mined_records};

    let (mut after, mut positions) = (None, Vec::new());
    loop {
        let page = reads.scan(acme_scan(read, after)).await.expect("a page");
        for batch in ipc::decode(&page.rows).expect("an arrow stream") {
            let rows = batch_to_mined_records(&batch, 0, ShapeValidation::Skip).expect("rows");
            positions.extend(rows.iter().map(|row| {
                let at = row.ingest_position.expect("a tail row's position");
                (at.seq, at.index)
            }));
        }
        match page.next {
            Some(next) => after = Some(next),
            None => break positions,
        }
    }
}

/// The file every published entry of the RFC0065.36 test names.
const PUBLISHED_KEY: &str = "data/tenant_id=acme/f.parquet";

/// A group whose named flusher, node 3, publishes only what the test
/// proposes for it, read through tail replica 4; and the log id of acme's
/// last batch, the last of four of five rows each.
struct ProposedTail {
    cluster: Cluster,
    leader: usize,
    cut: super::super::super::types::LogId,
    reads: TailReads,
    targets: Vec<Arc<super::super::super::proposals::Proposals>>,
}

impl ProposedTail {
    async fn start() -> Self {
        Self::reading(formed_store()).await
    }

    /// As [`Self::start`], tail replica 4 reading `store`.
    async fn reading(store: ourios_parquet::Store) -> Self {
        let shape = Shape {
            publishing: vec![Arc::new(holding(formed_store())), Arc::new(holding(store))],
            ..Shape::from((3, 2))
        };
        let (cluster, leader, cut, targets) = super::propose::proposing_in(shape).await;
        for i in 0..5 {
            let host = &cluster.node(i).host;
            host.server()
                .serve_read_indexes(Arc::new(Reads::new(host)) as _);
        }
        let reads = TailReads::new(&cluster.node(4).host, cluster.peers().clone());
        Self {
            cluster,
            leader,
            cut,
            reads,
            targets,
        }
    }

    /// The positions of acme's rows served at a read point fixed now.
    async fn serving(&self) -> Vec<(u64, u32)> {
        let read = self.tail(0).await.read;
        scanned(&self.reads, read).await
    }

    async fn tail(&self, from: u64) -> TailPoint {
        let query = TailQuery {
            group: GROUP,
            tenant: "acme".to_owned(),
            from,
        };
        self.reads.tail(query).await.expect("a read point")
    }

    /// Propose `entry` as the flusher; it must be appended, and its index.
    async fn propose(&self, entry: super::super::super::transport::propose::ProposedEntry) -> u64 {
        use super::super::super::transport::propose::{Outcome, Report};

        let report = Report {
            proposer: self.cluster.id(3),
            mined: Some(self.cut),
            unstarted: 0,
            entry: Some(entry),
        };
        let to = super::name(self.cluster.id(self.leader));
        let outcome = self
            .cluster
            .peers()
            .propose(
                &to,
                report.request(GROUP),
                std::time::Duration::from_secs(5),
            )
            .await;
        let Outcome::Accepted {
            appended: Some(appended),
        } = outcome
        else {
            panic!("appended, not {outcome:?}");
        };
        appended.index
    }

    /// Every node also answers `Erase` from anyone, reading erasure markers
    /// in the store returned, every tenant routed to [`GROUP`].
    fn erasing(&self) -> ourios_parquet::Store {
        use super::super::super::erasures::Erasures;
        use super::super::super::transport::tail::Clients;

        let markers = ourios_parquet::Store::in_memory();
        let one = std::num::NonZeroU32::new(1).expect("one");
        let layout = crate::replicated::layout::VotingLayout::new(["n0", "n1", "n2"], one, 3);
        for (i, target) in self.targets.iter().enumerate() {
            let server = self.cluster.node(i).host.server();
            server.admit_erase_clients(Clients::anyone());
            let erasures = Erasures::new(Arc::clone(target), layout.clone(), markers.clone());
            server.serve_erasures(Arc::new(erasures));
        }
        markers
    }

    /// Call `Erase` with `erasure` on the leader, as the compactor's fence.
    async fn erase(
        &self,
        erasure: ourios_wal::Erasure,
    ) -> super::super::super::transport::erase::Outcome {
        use super::super::super::transport::erase::EraseRequest;

        let to = super::name(self.cluster.id(self.leader));
        self.cluster
            .peers()
            .erase(
                &to,
                EraseRequest::of(GROUP, erasure),
                std::time::Duration::from_secs(5),
            )
            .await
    }

    /// Commit acme's five `lines` in `conversation` as one batch; its index.
    async fn commit(&self, conversation: &str, lines: &[&str], at: u64) -> u64 {
        use super::super::super::mining::tests::conversation_batch_at;

        let entry = conversation_batch_at(time(at), "acme", conversation, lines);
        commit_all(&self.cluster, self.leader, &[entry]).await
    }

    /// A published entry naming the whole batch `back` entries before the
    /// last, in [`PUBLISHED_KEY`].
    fn batch(&self, back: u64) -> super::super::super::transport::propose::ProposedEntry {
        self.batch_at(self.cut.index - back)
    }

    /// A published entry naming the whole five-row batch at `seq`, in
    /// [`PUBLISHED_KEY`].
    fn batch_at(&self, seq: u64) -> super::super::super::transport::propose::ProposedEntry {
        super::super::super::transport::propose::ProposedEntry::Published(ourios_wal::Published {
            proposer: *self.cluster.id(3).uuid().as_bytes(),
            key: PUBLISHED_KEY.to_owned(),
            runs: vec![ourios_wal::PublishedRun {
                seq,
                first_index: 0,
                count: 5,
            }],
        })
    }

    /// Every position of the batches `back` entries before the last, in
    /// log order: each batch holds five rows.
    fn rows_of(&self, backs: &[u64]) -> Vec<(u64, u32)> {
        let mut seqs: Vec<u64> = backs.iter().map(|back| self.cut.index - back).collect();
        seqs.sort_unstable();
        seqs.into_iter()
            .flat_map(|seq| (0..5).map(move |index| (seq, index)))
            .collect()
    }

    /// A checkpoint at the last batch, past every published entry's runs.
    fn checkpoint(&self) -> super::super::super::transport::propose::ProposedEntry {
        super::super::super::transport::propose::ProposedEntry::Checkpoint(
            super::super::super::transport::propose::ProposedCheckpoint {
                cut: self.cut,
                // The cut is below the published entries: the miner
                // configuration's kind is the highest the log holds there.
                highest_kind: 0x04,
            },
        )
    }
}

/// Scenario RFC0065.36 — a published row is served from the store only
/// (B14, B16), the tail arms on a running group. Once the flusher's
/// published entry applies, a read at or above it gets none of the rows
/// it names and the file's key, while a scan continuing a read point below
/// it still gets them; a second entry naming the same file hides its rows
/// too, the key named once; and once a checkpoint at or above the entries'
/// highest `seq` applies, the key is named no more.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rfc0065_36_a_published_row_is_served_from_the_store_only() {
    let group = ProposedTail::start().await;
    let before = group.tail(0).await;
    assert!(before.published.is_empty(), "nothing published yet");
    let every = group.rows_of(&[0, 1, 2, 3]);
    assert_eq!(scanned(&group.reads, before.read).await, every);

    group.propose(group.batch(3)).await;
    let once = group.tail(0).await;
    assert_eq!(once.published, [PUBLISHED_KEY], "the file's key");
    assert_eq!(
        scanned(&group.reads, once.read).await,
        group.rows_of(&[0, 1, 2]),
        "exactly the batch it names is the file's"
    );
    assert_eq!(
        scanned(&group.reads, before.read).await,
        every,
        "a scan below the entry still gets them"
    );

    group.propose(group.batch(2)).await;
    let twice = group.tail(0).await;
    assert_eq!(twice.published, [PUBLISHED_KEY], "named once");
    assert_eq!(
        scanned(&group.reads, twice.read).await,
        group.rows_of(&[0, 1])
    );

    group.propose(group.checkpoint()).await;
    // A querier reads the tail from the store's checkpoint on.
    let after = group.tail(group.cut.index).await;
    assert!(
        after.checkpoint >= group.cut.index,
        "the checkpoint applied"
    );
    assert!(
        after.published.is_empty(),
        "{:?} still named",
        after.published
    );
    group.cluster.shutdown().await;
}

/// The erasure of acme's `conversation`, requested in `markers`.
fn requested(markers: &ourios_parquet::Store, conversation: &str) -> ourios_wal::Erasure {
    crate::compactor::request_erasure(markers, "acme", conversation).expect("request");
    let pending = crate::compactor::pending_erasure(markers, "acme", conversation)
        .expect("read")
        .expect("requested");
    ourios_wal::Erasure {
        request: pending.requested_at_unix_nanos,
        tenant: "acme".to_owned(),
        column: "attr.gen_ai.conversation.id".to_owned(),
        value: conversation.to_owned(),
    }
}

/// The five positions of the batch at `seq`.
fn batch_rows(seq: u64) -> Vec<(u64, u32)> {
    (0..5).map(|index| (seq, index)).collect()
}

/// Scenario RFC0065.28 — the tail never resurrects an erased row, the tail
/// arms on a running group. A conversation's rows the flusher has stored
/// but not yet announced (its published entry paused) leave the tail when
/// the erasure's first entry commits; a matching row acknowledged after
/// that entry is served until the confirming second entry commits; the
/// paused published entry then commits and none of them returns; and once
/// the erasure is done a delayed `Erase` is refused `not_pending` with
/// nothing appended, so the conversation's rows acknowledged afterwards
/// are served; none returns while the tail replica's store is down. Its
/// store arms (the rewritten file answers; during an outage it is named in
/// `parquet_unavailable`) are the compactor's and the querier's.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rfc0065_28_the_tail_never_resurrects_an_erased_row() {
    use super::super::super::mining::GroupLogRead as _;
    use super::super::super::transport::erase::Outcome;

    let (store, outage) = super::super::super::log_ids::gated::with_outage(formed_store());
    let group = ProposedTail::reading(store).await;
    let markers = group.erasing();
    let lines = corpus();
    let every = group.rows_of(&[0, 1, 2, 3]);
    let erased = group.commit("c-1", &lines[20..25], 30).await;
    let kept = group.commit("c-2", &lines[25..30], 31).await;
    let served = |extra: &[u64]| {
        let mut rows = every.clone();
        rows.extend(extra.iter().flat_map(|&seq| batch_rows(seq)));
        rows
    };
    let erasure = requested(&markers, "c-1");

    let first = group.erase(erasure.clone()).await;
    assert!(matches!(first, Outcome::Accepted { .. }), "{first:?}");
    assert_eq!(group.serving().await, served(&[kept]), "c-1 left");

    let late = group.commit("c-1", &lines[30..35], 32).await;
    assert_eq!(
        group.serving().await,
        served(&[kept, late]),
        "a row acknowledged after the first entry is served"
    );
    let second = group.erase(erasure.clone()).await;
    assert!(matches!(second, Outcome::Accepted { .. }), "{second:?}");
    assert_eq!(
        group.serving().await,
        served(&[kept]),
        "until the confirming entry commits"
    );

    let resumed = group.batch_at(erased);
    let published = group.propose(resumed).await;
    let after = group.tail(0).await;
    assert_eq!(after.published, [PUBLISHED_KEY]);
    assert_eq!(scanned(&group.reads, after.read).await, served(&[kept]));
    outage.begin();
    assert_eq!(
        scanned(&group.reads, after.read).await,
        served(&[kept]),
        "nor during a store outage"
    );
    outage.end();

    assert_eq!(
        group.erase(done(&markers, "c-1")).await,
        Outcome::NotPending
    );
    let log = group
        .cluster
        .node(group.leader)
        .host
        .log(GROUP)
        .expect("hosted");
    assert!(log.entry(published + 1).is_none(), "nothing appended");
    let afterwards = group.commit("c-1", &lines[35..40], 33).await;
    assert_eq!(
        group.serving().await,
        served(&[kept, afterwards]),
        "rows acknowledged after the erasure are served"
    );
    group.cluster.shutdown().await;
}

/// The erasure of acme's `conversation`, its rows phase done, as its
/// marker then stands.
fn done(markers: &ourios_parquet::Store, conversation: &str) -> ourios_wal::Erasure {
    let marker = crate::compactor::erasure_marker_key("acme", conversation);
    markers
        .put_blocking(&marker, br#"{"phase":"tuples"}"#.to_vec())
        .expect("done");
    let pending = crate::compactor::pending_erasure(markers, "acme", conversation)
        .expect("read")
        .expect("still requested");
    ourios_wal::Erasure {
        request: pending.requested_at_unix_nanos,
        tenant: "acme".to_owned(),
        column: "attr.gen_ai.conversation.id".to_owned(),
        value: conversation.to_owned(),
    }
}
