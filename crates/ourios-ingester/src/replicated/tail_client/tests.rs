//! A querier's read of a tenant's tail: the cut from the store's layout,
//! formation and checkpoint, and the rows from a tail peer that hosts the
//! group, over the peer protocol.

use std::num::NonZeroU32;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use ourios_parquet::Store;

use super::{ABSENT_FOR_READS, GroupCut, TailFailure, TailReader, TenantTail};
use crate::replicated::layout::{LAYOUT_KEY, VotingLayout};
use crate::replicated::placement::group_of;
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
#[derive(Clone, Copy, PartialEq, Eq)]
enum Answer {
    Hosts,
    NotHosted,
    TooOld,
}

/// A fake tail peer's answer and the group of each read it served.
#[derive(Clone)]
struct Seen(Arc<Mutex<(Answer, Vec<u32>)>>);

impl Seen {
    fn answer(&self, answer: Answer) {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).0 = answer;
    }

    /// The group of every read it was asked.
    fn served(&self) -> Vec<u32> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .1
            .clone()
    }

    /// Every read it was asked, hosted or not.
    fn asked(&self) -> usize {
        self.served().len()
    }
}

/// A tail peer answering every read as its [`Seen`] says, recording it.
struct Fake(Seen);

fn template() -> TemplateDefinition {
    TemplateDefinition {
        template_id: 9,
        template_version: 1,
        template: "user <*> logged in".to_owned(),
    }
}

impl TailTarget for Fake {
    fn tail(&self, query: TailQuery) -> Tailing {
        let mut seen = self.0.0.lock().unwrap_or_else(PoisonError::into_inner);
        seen.1.push(query.group);
        let answer = match seen.0 {
            Answer::Hosts => Ok(TailPoint {
                read: 42,
                published: vec![format!("data/{}/published.parquet", query.tenant)],
                checkpoint: REPLICA_CUT,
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

/// A tail peer serving `answer` over loopback; its address and what it saw.
fn peer(answer: Answer) -> (String, Seen, Serving) {
    let seen = Seen(Arc::new(Mutex::new((answer, Vec::new()))));
    let server = ReplicationServer::<GroupSm>::default();
    server.serve_tails(Arc::new(Fake(seen.clone())), Clients::anyone());
    let (incoming, addr) = bind();
    (addr.to_string(), seen, serve(server, incoming))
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
    let (absent, absent_seen, _a) = peer(Answer::NotHosted);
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
        absent_seen.asked(),
        1,
        "a peer that does not host the group is asked once, then last"
    );
}

/// Reads spread across the tail peers that host a group.
#[tokio::test]
async fn reads_spread_across_the_hosts() {
    let (first, first_seen, _f) = peer(Answer::Hosts);
    let (second, second_seen, _s) = peer(Answer::Hosts);
    let reader = reader(store(), &[("t1", &first), ("t2", &second)]);
    let cuts = reader.cuts("acme").await.expect("cuts");

    for _ in 0..4 {
        reader.read("acme", &cuts, None).await.expect("read");
    }

    let reads = (first_seen.asked(), second_seen.asked());
    assert_eq!(reads, (2, 2), "each host serves half the reads");
}

/// A tenant of the two-group layout [`two_groups`] holds, in `group`.
fn tenant_in(group: u32) -> String {
    let groups = NonZeroU32::new(2).expect("two");
    (0..1_000)
        .map(|i| format!("tenant-{i}"))
        .find(|tenant| group_of(tenant.as_bytes(), groups) == group)
        .expect("a tenant")
}

/// A two-group cluster's store: group `g` formed under log `LOG + g`, each
/// log's checkpoint at seq 10.
fn two_groups() -> Store {
    let store = Store::in_memory();
    let layout = VotingLayout::new(VOTERS, NonZeroU32::new(2).expect("two"), 3);
    store
        .put_blocking(LAYOUT_KEY, layout.encode().expect("encode"))
        .expect("layout");
    for group in 0..2 {
        let members = (1..)
            .zip(VOTERS)
            .map(|(n, voter)| (voter.to_owned(), NodeId::from(n)))
            .collect();
        let formation = Formation::new(group, LOG + group, members, &VOTERS).expect("formation");
        store
            .put_blocking(&formed_key(group), formation.encode().expect("encode"))
            .expect("formation");
        let cut = CutId {
            log: LOG + group,
            seq: 10,
            term: 1,
        };
        store
            .put_blocking(&pointer::key(LOG + group), pointer::encode(cut))
            .expect("checkpoint");
    }
    store
}

/// Each group's reads spread across its hosts on their own: reads of two
/// groups taken in turn still reach every host for each group.
#[tokio::test]
async fn each_groups_reads_spread_on_their_own() {
    let (first, first_seen, _f) = peer(Answer::Hosts);
    let (second, second_seen, _s) = peer(Answer::Hosts);
    let reader = reader(two_groups(), &[("t1", &first), ("t2", &second)]);
    let tenants = [tenant_in(0), tenant_in(1)];
    let mut cuts = Vec::new();
    for tenant in &tenants {
        cuts.push(reader.cuts(tenant).await.expect("cuts"));
    }

    for _ in 0..4 {
        for (tenant, cut) in tenants.iter().zip(&cuts) {
            reader.read(tenant, cut, None).await.expect("read");
        }
    }

    for seen in [first_seen, second_seen] {
        let mut groups = seen.served();
        groups.sort_unstable();
        groups.dedup();
        assert_eq!(groups, [0, 1], "every host serves both groups");
    }
}

/// A peer that answered it does not host a group is taken in turn again
/// after [`ABSENT_FOR_READS`] of the group's reads, so one that has since
/// become a host, after a tail-pool change, serves reads.
#[tokio::test]
async fn a_peer_that_did_not_host_is_asked_again_later() {
    let (late, late_seen, _l) = peer(Answer::NotHosted);
    let (host, _, _h) = peer(Answer::Hosts);
    let reader = reader(store(), &[("t1", &late), ("t2", &host)]);
    let cuts = reader.cuts("acme").await.expect("cuts");
    while late_seen.asked() == 0 {
        reader.read("acme", &cuts, None).await.expect("read");
    }
    late_seen.answer(Answer::Hosts);
    let asked = late_seen.asked();

    for _ in 0..2 * ABSENT_FOR_READS {
        reader.read("acme", &cuts, None).await.expect("read");
    }

    assert!(
        late_seen.asked() > asked,
        "the peer is asked again, and serves once it hosts the group"
    );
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

/// RFC 0065 §3.8: a store read that fails, as a denied one does, is an
/// error, never an absence, for the layout, the formation and the
/// checkpoint alike, so no tail is silently left out.
#[tokio::test]
async fn a_failed_store_read_is_unavailable_not_absent() {
    use crate::replicated::write::tests::outage;

    let (store, down) = outage::over(Store::in_memory());
    layout(&store);
    let unavailable = |group| move |read: &Result<Vec<GroupCut>, TailFailure>| matches!(read, Err(TailFailure::Unavailable { group: g, .. }) if *g == group);

    down.begin();
    let read = reader(store.clone(), &[]).cuts("acme").await;
    assert!(unavailable(None)(&read), "layout: {read:?}");
    down.end();

    let formation_reader = reader(store.clone(), &[]);
    assert_eq!(
        formation_reader.cuts("acme").await,
        Ok(Vec::new()),
        "not formed"
    );
    form(&store);
    down.begin();
    let read = formation_reader.cuts("acme").await;
    assert!(unavailable(Some(0))(&read), "formation: {read:?}");
    down.end();

    checkpoint(&store);
    let checkpoint_reader = reader(store.clone(), &[]);
    assert_eq!(
        checkpoint_reader.cuts("acme").await,
        Ok(vec![GroupCut { group: 0, cut: 10 }])
    );
    down.begin();
    let read = checkpoint_reader.cuts("acme").await;
    assert!(unavailable(Some(0))(&read), "checkpoint: {read:?}");
}

/// A peer that cannot answer is asked last too, so the hosts that can
/// share the reads evenly rather than the one after it taking them.
#[tokio::test]
async fn a_peer_that_cannot_answer_does_not_skew_the_hosts() {
    let (first, first_seen, _f) = peer(Answer::Hosts);
    let (second, second_seen, _s) = peer(Answer::Hosts);
    let reader = reader(
        store(),
        &[("t1", "127.0.0.1:1"), ("t2", &first), ("t3", &second)],
    );
    let cuts = reader.cuts("acme").await.expect("cuts");

    for _ in 0..12 {
        reader.read("acme", &cuts, None).await.expect("read");
    }

    let (first, second) = (first_seen.asked(), second_seen.asked());
    assert!(first.abs_diff(second) <= 1, "{first} and {second} reads");
}

/// #1438: rotation follows the peer that served last, not a count over a
/// host list whose length changes as a failed peer's demotion expires, so
/// three hosts beside an unreachable peer share reads evenly across many
/// cooldowns.
#[tokio::test]
async fn hosts_share_reads_evenly_across_demotion_expiries() {
    let (first, first_seen, _f) = peer(Answer::Hosts);
    let (second, second_seen, _s) = peer(Answer::Hosts);
    let (third, third_seen, _t) = peer(Answer::Hosts);
    let reader = reader(
        store(),
        &[
            ("t0", "127.0.0.1:1"),
            ("t1", &first),
            ("t2", &second),
            ("t3", &third),
        ],
    );
    let cuts = reader.cuts("acme").await.expect("cuts");
    let reads = 6 * usize::try_from(ABSENT_FOR_READS).expect("small");

    for _ in 0..reads {
        reader.read("acme", &cuts, None).await.expect("read");
    }

    let served = [first_seen.asked(), second_seen.asked(), third_seen.asked()];
    let (fewest, most) = (served.iter().min(), served.iter().max());
    assert!(
        most.zip(fewest)
            .is_some_and(|(most, fewest)| most - fewest <= 1),
        "{served:?} reads across {reads}"
    );
}

/// Reads of one group dispatched together, before any completes, start at
/// different hosts: the turn is taken when a read starts, not when it ends.
#[test]
fn reads_dispatched_together_start_at_each_host_in_turn() {
    let hosts = ["t1", "t2", "t3"];
    let reader = reader(Store::in_memory(), &hosts.map(|id| (id, "127.0.0.1:1")));

    let firsts: Vec<String> = (0..6)
        .map(|_| reader.next_peer(0, &[]).expect("a host"))
        .collect();

    let (once, twice) = firsts.split_at(3);
    let mut seen = once.to_vec();
    seen.sort_unstable();
    assert_eq!(seen, hosts, "each host starts one of the first three reads");
    assert_eq!(once, twice, "then the same turn again");
}

/// #1438 under overlapping reads: batches of reads dispatched before any
/// answers, the unreachable peer's reads falling back to the next host,
/// across many demotion expiries. Every attempt, a fallback included,
/// takes a turn from the one rotation, so the healthy hosts' shares stay
/// within one read of each other.
#[test]
fn fallbacks_take_turns_from_the_one_rotation() {
    let ids = ["u", "a", "b", "c"];
    let reader = reader(Store::in_memory(), &ids.map(|id| (id, "127.0.0.1:1")));
    let mut served = std::collections::BTreeMap::<String, usize>::new();
    let rounds = 12 * usize::try_from(ABSENT_FOR_READS).expect("small");

    for _ in 0..rounds {
        let batch: Vec<String> = (0..8)
            .map(|_| reader.next_peer(0, &[]).expect("a peer"))
            .collect();
        for first in batch {
            let host = if first == "u" {
                reader.lost(0, "u");
                reader.next_peer(0, &["u".to_owned()]).expect("a host")
            } else {
                first
            };
            reader.found(0, &host);
            *served.entry(host).or_default() += 1;
        }
    }

    let shares: Vec<usize> = ["a", "b", "c"].iter().map(|h| served[*h]).collect();
    let (fewest, most) = (shares.iter().min(), shares.iter().max());
    assert!(
        most.zip(fewest)
            .is_some_and(|(most, fewest)| most - fewest <= 1),
        "{shares:?}"
    );
}

/// The cut a fake tail replica reports, above the store's checkpoint so a
/// test can tell which it read.
const REPLICA_CUT: u64 = 12;

/// RFC 0065 §6.7 and §3.8: during a store outage the reader keeps the
/// layout and formation it read, and takes the cut from a tail replica,
/// which holds it as the last checkpoint it applied.
#[tokio::test]
async fn during_an_outage_the_cut_comes_from_a_tail_replica() {
    use crate::replicated::write::tests::outage;

    let (host, _, _h) = peer(Answer::Hosts);
    let (store, down) = outage::over(store());
    let reader = reader(store, &[("t1", &host)]);
    let before = reader.cuts("acme").await.expect("cuts");
    assert_eq!(before, [GroupCut { group: 0, cut: 10 }], "from the store");

    down.begin();
    let during = reader.cuts("acme").await.expect("cuts during the outage");

    assert_eq!(
        during,
        [GroupCut {
            group: 0,
            cut: REPLICA_CUT
        }]
    );
}

/// A checkpoint read the store denies is a configuration error, never an
/// outage: it is not answered from a tail replica (RFC 0065 §3.8).
#[tokio::test]
async fn a_denied_checkpoint_read_is_not_an_outage() {
    use crate::replicated::write::tests::outage;

    let (host, seen, _h) = peer(Answer::Hosts);
    let (store, down) = outage::over(store());
    let reader = reader(store, &[("t1", &host)]);
    reader.cuts("acme").await.expect("cuts");

    down.deny();
    let read = reader.cuts("acme").await;

    assert!(
        matches!(read, Err(TailFailure::Unavailable { group: Some(0), .. })),
        "{read:?}"
    );
    assert_eq!(seen.asked(), 0, "no tail replica asked");
}

/// A reader that never read the layout cannot place the tenant during an
/// outage, so no replica can give it a cut: unavailable, naming no group.
#[tokio::test]
async fn an_outage_before_the_layout_was_read_stays_unavailable() {
    use crate::replicated::write::tests::outage;

    let (host, _, _h) = peer(Answer::Hosts);
    let (store, down) = outage::over(store());
    let reader = reader(store, &[("t1", &host)]);

    down.begin();
    let read = reader.cuts("acme").await;

    assert!(
        matches!(read, Err(TailFailure::Unavailable { group: None, .. })),
        "{read:?}"
    );
}
