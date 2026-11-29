//! A querier's read of a tenant's tail: the cut from the store's layout,
//! formation and checkpoint, and the rows from a tail peer that hosts the
//! group, over the peer protocol.

use std::num::NonZeroU32;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use ourios_parquet::Store;

use super::{GroupCut, TailFailure, TailReader, TenantTail};
use crate::replicated::layout::{LAYOUT_KEY, VotingLayout};
use crate::replicated::raft::bundle::{CutId, pointer};
use crate::replicated::raft::cluster::{Serving, bind, serve};
use crate::replicated::raft::formation::{Formation, formed_key};
use crate::replicated::raft::state_machine::GroupSm;
use crate::replicated::raft::transport::tail::{
    Clients, Refusal, ScanPage, ScanQuery, Scanning, TailPoint, TailQuery, TailTarget, Tailing,
    TemplateDefinition, WirePosition,
};
use crate::replicated::raft::transport::{Peers, ReplicationServer};
use crate::replicated::raft::types::NodeId;

const VOTERS: [&str; 3] = ["v1", "v2", "v3"];
const LOG: u32 = 7;
const PATIENCE: Duration = Duration::from_secs(5);

/// How a fake tail peer answers.
#[derive(Clone, Copy)]
enum Answer {
    Hosts,
    NotHosted,
    TooOld,
}

/// A tail peer answering every read as `answer` says, counting its reads.
struct Fake {
    answer: Answer,
    reads: Arc<AtomicUsize>,
}

fn template() -> TemplateDefinition {
    TemplateDefinition {
        template_id: 9,
        template_version: 1,
        template: "user <*> logged in".to_owned(),
    }
}

impl TailTarget for Fake {
    fn tail(&self, query: TailQuery) -> Tailing {
        self.reads.fetch_add(1, Ordering::SeqCst);
        let answer = match self.answer {
            Answer::Hosts => Ok(TailPoint {
                read: 42,
                published: vec![format!("data/{}/published.parquet", query.tenant)],
            }),
            Answer::NotHosted => Err(Refusal::NotHosted),
            Answer::TooOld => Err(Refusal::TooOld { oldest: 99 }),
        };
        Box::pin(async move { answer })
    }

    fn scan(&self, query: ScanQuery) -> Scanning {
        assert_eq!(
            (query.from, query.read),
            (10, 42),
            "scanned as of the read point"
        );
        let page = match query.after {
            None => ScanPage {
                rows: vec![1],
                templates: vec![template()],
                next: Some(WirePosition { seq: 1, index: 0 }),
            },
            Some(_) => ScanPage {
                rows: vec![2],
                templates: Vec::new(),
                next: None,
            },
        };
        Box::pin(async move { Ok(page) })
    }
}

/// A tail peer serving `answer` over loopback; its address and read count.
fn peer(answer: Answer) -> (String, Arc<AtomicUsize>, Serving) {
    let reads = Arc::new(AtomicUsize::new(0));
    let server = ReplicationServer::<GroupSm>::default();
    let target = Fake {
        answer,
        reads: Arc::clone(&reads),
    };
    server.serve_tails(Arc::new(target), Clients::anyone());
    let (incoming, addr) = bind();
    (addr.to_string(), reads, serve(server, incoming))
}

/// The store a single-group cluster leaves: its layout, its group's
/// formation under [`LOG`], and that log's checkpoint at seq 10.
fn store() -> Store {
    let store = Store::in_memory();
    layout(&store);
    form(&store);
    checkpoint(&store);
    store
}

fn layout(store: &Store) {
    let layout = VotingLayout::new(VOTERS, NonZeroU32::MIN, 3);
    store
        .put_blocking(LAYOUT_KEY, layout.encode().expect("encode"))
        .expect("layout");
}

fn form(store: &Store) {
    let members = (1..)
        .zip(VOTERS)
        .map(|(n, voter)| (voter.to_owned(), NodeId::from(n)))
        .collect();
    let formation = Formation::new(0, LOG, members, &VOTERS).expect("formation");
    store
        .put_blocking(&formed_key(0), formation.encode().expect("encode"))
        .expect("formation");
}

fn checkpoint(store: &Store) {
    let cut = CutId {
        log: LOG,
        seq: 10,
        term: 1,
    };
    store
        .put_blocking(&pointer::key(LOG), pointer::encode(cut))
        .expect("checkpoint");
}

/// A reader over `store` asking the tail peers at `addresses` in order of
/// their ids.
fn reader(store: Store, addresses: &[(&str, &str)]) -> TailReader {
    let addresses: Vec<(String, String)> = addresses
        .iter()
        .map(|&(id, addr)| (id.to_owned(), addr.to_owned()))
        .collect();
    let ids = addresses.iter().map(|(id, _)| id.clone()).collect();
    let peers = Peers::plaintext().with_addresses(addresses);
    TailReader::new(store, peers, ids, PATIENCE)
}

/// RFC 0065 §6.7 step 1: a tenant's cut comes from the store's layout, its
/// group's formation and that log's checkpoint. Nothing is replicated yet
/// while the layout is absent or the group has not formed, and a group
/// formed before its first checkpoint has cut 0. An absence is never kept.
#[tokio::test]
async fn the_cut_follows_the_layout_formation_and_checkpoint() {
    let store = Store::in_memory();
    let reader = reader(store.clone(), &[]);

    assert_eq!(reader.cuts("acme").await, Ok(Vec::new()), "no layout");
    layout(&store);
    assert_eq!(reader.cuts("acme").await, Ok(Vec::new()), "not formed");
    form(&store);
    assert_eq!(
        reader.cuts("acme").await,
        Ok(vec![GroupCut { group: 0, cut: 0 }]),
        "no checkpoint yet"
    );
    checkpoint(&store);
    assert_eq!(
        reader.cuts("acme").await,
        Ok(vec![GroupCut { group: 0, cut: 10 }])
    );
}

/// RFC 0065 §3.8: a peer that does not host the group is passed over, and
/// asked last from then on, and the host's read point, published keys,
/// every page and the templates they reference are read.
#[tokio::test]
async fn the_tail_is_read_from_a_peer_that_hosts_the_group() {
    let (absent, absent_reads, _a) = peer(Answer::NotHosted);
    let (host, _, _h) = peer(Answer::Hosts);
    let reader = reader(store(), &[("t1", &absent), ("t2", &host)]);
    let cuts = reader.cuts("acme").await.expect("cuts");

    for _ in 0..4 {
        let tail = reader.read("acme", &cuts, None).await.expect("read");

        assert_eq!(
            tail,
            TenantTail {
                published: vec!["data/acme/published.parquet".to_owned()],
                pages: vec![vec![1], vec![2]],
                templates: vec![template()],
            }
        );
    }
    assert_eq!(
        absent_reads.load(Ordering::SeqCst),
        1,
        "a peer that does not host the group is asked once, then last"
    );
}

/// Reads spread across the tail peers that host a group.
#[tokio::test]
async fn reads_spread_across_the_hosts() {
    let (first, first_reads, _f) = peer(Answer::Hosts);
    let (second, second_reads, _s) = peer(Answer::Hosts);
    let reader = reader(store(), &[("t1", &first), ("t2", &second)]);
    let cuts = reader.cuts("acme").await.expect("cuts");

    for _ in 0..4 {
        reader.read("acme", &cuts, None).await.expect("read");
    }

    let reads = (
        first_reads.load(Ordering::SeqCst),
        second_reads.load(Ordering::SeqCst),
    );
    assert_eq!(reads, (2, 2), "each host serves half the reads");
}

/// A cut below the tail is too old: the querier reads the cuts again.
#[tokio::test]
async fn a_cut_below_the_tail_is_too_old() {
    let (host, _, _h) = peer(Answer::TooOld);
    let reader = reader(store(), &[("t1", &host)]);
    let cuts = reader.cuts("acme").await.expect("cuts");

    assert_eq!(
        reader.read("acme", &cuts, None).await,
        Err(TailFailure::TooOld { group: 0 })
    );
}

/// A group whose tail no peer can serve is unavailable, never empty.
#[tokio::test]
async fn a_group_no_peer_serves_is_unavailable() {
    let (absent, _, _a) = peer(Answer::NotHosted);
    let reader = reader(store(), &[("t1", &absent), ("t2", "127.0.0.1:1")]);
    let cuts = reader.cuts("acme").await.expect("cuts");

    let read = reader.read("acme", &cuts, None).await;

    assert!(
        matches!(read, Err(TailFailure::Unavailable { group: Some(0), .. })),
        "{read:?}"
    );
}
