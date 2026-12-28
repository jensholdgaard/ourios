//! `Erase` on the in-process cluster (RFC 0065 §6.8): the leader checks a
//! compactor's erasure in the RFC's order and appends the entry it
//! accepts, which every replica's log then holds.

use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::Duration;

use ourios_parquet::Store;
use ourios_wal::{Control, Erasure};

use super::super::super::erasures::Erasures;
use super::super::super::mining::GroupLogRead as _;
use super::super::super::transport::erase::{EraseRequest, Outcome};
use super::super::super::transport::tail::Clients;
use super::super::super::types::GroupEntry;
use super::propose::proposing_with_targets;
use super::{Cluster, GROUP, name};
use crate::compactor::{pending_erasure, request_erasure};
use crate::replicated::layout::VotingLayout;

const COMMIT: Duration = Duration::from_secs(5);

/// A tenant `layout` routes to `group`.
fn tenant_in(layout: &VotingLayout, group: u32) -> String {
    (0..1_000)
        .map(|n| format!("tenant-{n}"))
        .find(|tenant| layout.group_of(tenant) == group)
        .expect("some tenant routes there")
}

/// The proposing cluster, every node also answering erasures through the
/// same groups, routing over two groups and reading markers in one store;
/// its leader, the store and the layout.
async fn erasing() -> (Cluster, usize, Store, VotingLayout) {
    let (cluster, leader, _, targets) = proposing_with_targets().await;
    let store = Store::in_memory();
    let layout = VotingLayout::new(["n0", "n1", "n2"], NonZeroU32::new(2).expect("two"), 3);
    for (i, target) in targets.into_iter().enumerate() {
        let server = cluster.node(i).host.server();
        server.admit_erase_clients(Clients::anyone());
        let erasures = Erasures::new(target, layout.clone(), store.clone());
        server.serve_erasures(Arc::new(erasures));
    }
    (cluster, leader, store, layout)
}

/// The erasure of `conversation` in `tenant`, requested in `store`, with
/// its marker's write time.
fn requested(store: &Store, tenant: &str, conversation: &str) -> Erasure {
    request_erasure(store, tenant, conversation).expect("request");
    let pending = pending_erasure(store, tenant, conversation)
        .expect("read")
        .expect("requested");
    Erasure {
        request: pending.requested_at_unix_nanos,
        tenant: tenant.to_owned(),
        column: "attr.gen_ai.conversation.id".to_owned(),
        value: conversation.to_owned(),
    }
}

async fn erase(cluster: &Cluster, to: usize, request: EraseRequest) -> Outcome {
    cluster
        .peers()
        .erase(&name(cluster.id(to)), request, COMMIT)
        .await
}

/// RFC 0065 §6.8: the leader appends a pending request's erasure entry,
/// whatever group-member reads it, and answers its committed log id; every
/// replica's log holds it there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_leader_appends_a_pending_requests_erasure() {
    let (cluster, leader, store, layout) = erasing().await;
    let erasure = requested(&store, &tenant_in(&layout, GROUP), "c-1");

    let outcome = erase(&cluster, leader, EraseRequest::of(GROUP, erasure.clone())).await;

    let Outcome::Accepted { appended } = outcome else {
        panic!("accepted, not {outcome:?}");
    };
    let expected = GroupEntry::Control(Control::Erasure(erasure));
    for i in 0..5 {
        let log = cluster.node(i).host.log(GROUP).expect("hosted");
        let held = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(entry) = log.entry(appended.index) {
                    break entry;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("replicated");
        assert!(
            matches!(held.payload, openraft::EntryPayload::Normal(ref e) if *e == expected),
            "node {i}"
        );
    }
    cluster.shutdown().await;
}

/// RFC 0065 §6.8 checks 2 to 5: a follower answers `not_leader` naming the
/// leader; the leader refuses a malformed entry, a tenant that routes to
/// another group, and a request whose marker has another write time.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_leader_refuses_each_erasure_its_checks_fail() {
    let (cluster, leader, store, layout) = erasing().await;
    let follower = (0..3).find(|&i| i != leader).expect("a follower");
    let pending = requested(&store, &tenant_in(&layout, GROUP), "c-1");

    let not_leader = erase(&cluster, follower, EraseRequest::of(GROUP, pending.clone())).await;
    let malformed = erase(
        &cluster,
        leader,
        EraseRequest {
            entry: vec![0x06, 1, 2],
            ..EraseRequest::of(GROUP, pending.clone())
        },
    )
    .await;
    let elsewhere = requested(&store, &tenant_in(&layout, GROUP + 1), "c-1");
    let wrong_group = erase(&cluster, leader, EraseRequest::of(GROUP, elsewhere)).await;
    let stale = Erasure {
        request: pending.request + 1,
        ..pending.clone()
    };
    let not_pending = erase(&cluster, leader, EraseRequest::of(GROUP, stale)).await;
    let unrequested = Erasure {
        value: "c-2".to_owned(),
        ..pending
    };
    let never = erase(&cluster, leader, EraseRequest::of(GROUP, unrequested)).await;

    assert_eq!(
        not_leader,
        Outcome::NotLeader {
            leader: Some(name(cluster.id(leader)))
        }
    );
    assert!(matches!(malformed, Outcome::Malformed(_)), "{malformed:?}");
    assert_eq!(wrong_group, Outcome::WrongGroup);
    assert_eq!(not_pending, Outcome::NotPending);
    assert_eq!(never, Outcome::NotPending);
    cluster.shutdown().await;
}

/// RFC 0065 §6.8 check 6: while a member reads only through the published
/// kind, the leader refuses the first erasure as `kind_unsupported`, and
/// appends the same one once the member reads the erasure kind.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_first_erasure_waits_for_every_member_to_read_its_kind() {
    use super::super::super::transport::Identity;
    let (cluster, leader, store, layout) = erasing().await;
    let member = (0..5).find(|&i| i != leader).expect("another member");
    let reads_up_to = |kind| {
        let identity = Identity {
            highest_control_kind: kind,
            ..Identity::new(name(cluster.id(member)), cluster.id(member))
        };
        cluster.node(member).host.server().identify_as(identity);
    };
    let erasure = requested(&store, &tenant_in(&layout, GROUP), "c-1");

    reads_up_to(ourios_wal::Published::KIND);
    let held = erase(&cluster, leader, EraseRequest::of(GROUP, erasure.clone())).await;
    assert_eq!(held, Outcome::KindUnsupported);

    reads_up_to(Erasure::KIND);
    let admitted = erase(&cluster, leader, EraseRequest::of(GROUP, erasure)).await;
    assert!(matches!(admitted, Outcome::Accepted { .. }), "{admitted:?}");
    cluster.shutdown().await;
}

/// RFC 0065 §6.8 check 5: a request past its rows phase appends nothing,
/// even with its marker's current write time, before kind 0x06 is in the
/// log and after: an erasure already done appends nothing more.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_request_past_its_rows_phase_appends_nothing() {
    let (cluster, leader, store, layout) = erasing().await;
    let tenant = tenant_in(&layout, GROUP);
    let log = cluster.node(leader).host.log(GROUP).expect("hosted");
    let tuples_phase = |conversation: &str| {
        let marker = crate::compactor::erasure_marker_key(&tenant, conversation);
        store
            .put_blocking(&marker, br#"{"phase":"tuples"}"#.to_vec())
            .expect("advance");
        let advanced = pending_erasure(&store, &tenant, conversation)
            .expect("read")
            .expect("still requested");
        Erasure {
            request: advanced.requested_at_unix_nanos,
            tenant: tenant.clone(),
            column: "attr.gen_ai.conversation.id".to_owned(),
            value: conversation.to_owned(),
        }
    };

    requested(&store, &tenant, "c-1");
    let done = tuples_phase("c-1");
    let before = erase(&cluster, leader, EraseRequest::of(GROUP, done)).await;
    assert_eq!(before, Outcome::NotPending, "before 0x06 is in the log");
    assert!(
        !log_holds_an_erasure(log),
        "nothing appended for a done request"
    );

    let pending = requested(&store, &tenant, "c-2");
    let accepted = erase(&cluster, leader, EraseRequest::of(GROUP, pending)).await;
    assert!(matches!(accepted, Outcome::Accepted { .. }), "{accepted:?}");
    let done = tuples_phase("c-2");
    let after = erase(&cluster, leader, EraseRequest::of(GROUP, done)).await;
    assert_eq!(after, Outcome::NotPending, "after 0x06 is in the log");
    cluster.shutdown().await;
}

/// Whether `log` holds any erasure entry.
fn log_holds_an_erasure(log: &super::super::super::log_store::GroupLogReader) -> bool {
    (0..1_000).any(|index| {
        log.entry(index).is_some_and(|entry| {
            matches!(
                entry.payload,
                openraft::EntryPayload::Normal(GroupEntry::Control(Control::Erasure(_)))
            )
        })
    })
}

/// The compactor's fence (RFC 0065 §6.7) commits a request's erasure entry
/// through the group's leader, following a follower's hint, from the
/// layout recorded in the store; a refused entry fails the fence.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_compactors_fence_commits_an_erasure_through_the_leader() {
    use crate::replicated::erase_fence::EraseFence;
    use crate::replicated::layout::LAYOUT_KEY;

    let (cluster, leader, _, targets) = proposing_with_targets().await;
    let store = Store::in_memory();
    let voters: Vec<String> = (0..3).map(|i| name(cluster.id(i))).collect();
    let layout = VotingLayout::new(voters, NonZeroU32::new(1).expect("one"), 3);
    store
        .put_blocking(LAYOUT_KEY, layout.encode().expect("encode"))
        .expect("record the layout");
    for (i, target) in targets.into_iter().enumerate() {
        let server = cluster.node(i).host.server();
        server.admit_erase_clients(Clients::anyone());
        server.serve_erasures(Arc::new(Erasures::new(
            target,
            layout.clone(),
            store.clone(),
        )));
    }
    request_erasure(&store, "acme", "c-1").expect("request");
    let request = pending_erasure(&store, "acme", "c-1")
        .expect("read")
        .expect("requested");
    let fence = Arc::new(EraseFence::new(
        cluster.peers().clone(),
        store.clone(),
        "attr.gen_ai.conversation.id".to_owned(),
        (COMMIT, tokio::runtime::Handle::current()),
    ));

    let fenced = {
        let (fence, request) = (Arc::clone(&fence), request.clone());
        tokio::task::spawn_blocking(move || fence.fence(&request))
            .await
            .expect("join")
    };
    assert_eq!(fenced, Ok(()));
    let log = cluster.node(leader).host.log(GROUP).expect("hosted");
    let expected = Erasure {
        request: request.requested_at_unix_nanos,
        tenant: "acme".to_owned(),
        column: "attr.gen_ai.conversation.id".to_owned(),
        value: "c-1".to_owned(),
    };
    assert_eq!(
        erasures_in(log),
        [expected],
        "the leader's log holds the request's entry, naming the erasure column"
    );

    let stale = crate::compactor::ErasureRequest {
        requested_at_unix_nanos: request.requested_at_unix_nanos + 1,
        ..request
    };
    let refused = tokio::task::spawn_blocking(move || fence.fence(&stale))
        .await
        .expect("join");
    assert!(
        refused.as_ref().is_err_and(|why| why.contains("refused")),
        "{refused:?}"
    );
    cluster.shutdown().await;
}

/// Every erasure entry `log` holds, in log order.
fn erasures_in(log: &super::super::super::log_store::GroupLogReader) -> Vec<Erasure> {
    (0..1_000)
        .filter_map(|index| log.entry(index))
        .filter_map(|entry| match entry.payload {
            openraft::EntryPayload::Normal(GroupEntry::Control(Control::Erasure(erasure))) => {
                Some(erasure)
            }
            _ => None,
        })
        .collect()
}
