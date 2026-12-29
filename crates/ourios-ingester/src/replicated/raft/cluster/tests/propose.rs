//! `Propose` on the in-process cluster (RFC 0065 §6.8): the leader checks
//! a flusher's proposal in the RFC's order and appends the checkpoint it
//! accepts, which every replica then applies.

use std::sync::Arc;
use std::time::Duration;

use openraft::async_runtime::WatchReceiver as _;
use openraft::raft::{TransferLeaderError, TransferLeaderRequest};
use ourios_wal::Control;

use super::super::super::id_blocks::Reported;
use super::super::super::mining::GroupLogRead as _;
use super::super::super::mining::tests::{batch_at, block, corpus, time};
use super::super::super::proposals::Proposals;
use super::super::super::telemetry::Meters;
use super::super::super::transport::Identity;
use super::super::super::transport::propose::{Outcome, ProposedCheckpoint, ProposedEntry, Report};
use super::super::super::types::{GroupEntry, LogId, NodeId};
use super::super::Shape;
use super::mining::{commit_all, with_learners};
use super::{Cluster, GROUP, name};

const COMMIT: Duration = Duration::from_secs(5);
/// The miner configuration's kind, the highest the group's log holds.
const HIGHEST_KIND: u8 = 0x04;

/// A group of three voters and two tail learners, node 3 named its
/// flusher, every node answering proposals; its leader, and the log id
/// of its last entry.
async fn proposing() -> (Cluster, usize, LogId) {
    let (cluster, leader, cut, _) = proposing_with_targets().await;
    (cluster, leader, cut)
}

/// As [`proposing`], with each node's `Propose` target.
pub(super) async fn proposing_with_targets() -> (Cluster, usize, LogId, Vec<Arc<Proposals>>) {
    proposing_in(Shape::from((3, 2))).await
}

/// As [`proposing_with_targets`], on a cluster of `shape`: three voters
/// and two tail learners, however they publish.
pub(super) async fn proposing_in(shape: Shape) -> (Cluster, usize, LogId, Vec<Arc<Proposals>>) {
    let (cluster, _mined) = Cluster::start_mining(shape, &[GROUP], |_| Meters::global()).await;
    let mut targets = Vec::new();
    for i in 0..5 {
        let host = &cluster.node(i).host;
        let target = Arc::new(Proposals::new(host, cluster.peers()));
        host.server().serve_proposals(Arc::clone(&target) as _);
        targets.push(target);
    }
    let leader = with_learners(&cluster, 3..5).await;
    let named = *cluster.id(3).uuid().as_bytes();
    let mut entries = vec![
        block(0, 10_000),
        GroupEntry::Control(Control::FlusherAssignment(named)),
    ];
    let lines = corpus();
    entries.extend(
        lines[..20]
            .chunks(5)
            .enumerate()
            .map(|(n, chunk)| batch_at(time(n as u64 + 1), "acme", chunk)),
    );
    let last = commit_all(&cluster, leader, &entries).await;
    let log = cluster.node(leader).host.log(GROUP).expect("hosted");
    let cut = log.entry(last).expect("the last entry").log_id;
    (cluster, leader, cut, targets)
}

fn report(proposer: NodeId, cut: LogId) -> Report {
    Report {
        proposer,
        mined: Some(cut),
        unstarted: 0,
        entry: Some(ProposedEntry::Checkpoint(ProposedCheckpoint {
            cut,
            highest_kind: HIGHEST_KIND,
        })),
    }
}

async fn propose(cluster: &Cluster, to: usize, report: &Report) -> Outcome {
    cluster
        .peers()
        .propose(&name(cluster.id(to)), report.request(GROUP), COMMIT)
        .await
}

/// Every node's checkpoint cut once it reaches `cut`; fails after 10 s.
async fn applied_everywhere(cluster: &Cluster, cut: LogId) {
    for i in 0..5 {
        let sm = cluster.node(i).host.state_machine(GROUP).expect("hosted");
        let mut cuts = sm.checkpoints();
        let reached = tokio::time::timeout(
            Duration::from_secs(10),
            cuts.wait_for(|applied| *applied >= Some(cut)),
        )
        .await;
        assert!(matches!(reached, Ok(Ok(_))), "node {i} never applied {cut}");
    }
}

/// RFC 0065 §6.8: the leader appends the named flusher's checkpoint and
/// answers its committed log id, and every replica applies it; a second
/// copy is refused as `stale`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_leader_appends_the_named_flushers_checkpoint() {
    let (cluster, leader, cut) = proposing().await;
    let flusher = report(cluster.id(3), cut);

    let outcome = propose(&cluster, leader, &flusher).await;

    let Outcome::Accepted {
        appended: Some(appended),
    } = outcome
    else {
        panic!("accepted with an entry, not {outcome:?}");
    };
    assert!(appended.index > cut.index);
    applied_everywhere(&cluster, cut).await;
    let again = propose(&cluster, leader, &flusher).await;
    assert!(matches!(again, Outcome::Stale(_)), "{again:?}");
    cluster.shutdown().await;
}

/// RFC 0065 §6.7, §6.8: the leader appends the named flusher's published
/// entry, naming committed batches, and every replica's log holds it at
/// the answered index; one naming an entry that is no batch is `stale`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_leader_appends_the_named_flushers_published_entry() {
    let (cluster, leader, cut) = proposing().await;
    let published = |seq| ourios_wal::Published {
        proposer: *cluster.id(3).uuid().as_bytes(),
        key: "data/tenant_id=acme/f.parquet".to_owned(),
        runs: vec![ourios_wal::PublishedRun {
            seq,
            first_index: 0,
            count: 5,
        }],
    };
    let flusher = Report {
        entry: Some(ProposedEntry::Published(published(cut.index))),
        ..report(cluster.id(3), cut)
    };

    let outcome = propose(&cluster, leader, &flusher).await;

    let Outcome::Accepted {
        appended: Some(appended),
    } = outcome
    else {
        panic!("accepted with an entry, not {outcome:?}");
    };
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
        let expected = GroupEntry::Control(Control::Published(published(cut.index)));
        assert!(
            matches!(held.payload, openraft::EntryPayload::Normal(ref e) if *e == expected),
            "node {i}"
        );
    }
    let not_a_batch = Report {
        entry: Some(ProposedEntry::Published(published(cut.index - 4))),
        ..report(cluster.id(3), cut)
    };
    let refused = propose(&cluster, leader, &not_a_batch).await;
    assert!(matches!(refused, Outcome::Stale(_)), "{refused:?}");
    cluster.shutdown().await;
}

/// RFC 0065 §6.5, §6.8 check 6: while a member answers `Identify` reading
/// only through `0x04`, the leader refuses the first published entry as
/// `kind_unsupported` and appends nothing; once it reads `0x05` the same
/// proposal is appended.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_published_entry_waits_for_every_member_to_read_its_kind() {
    let (cluster, leader, cut) = proposing().await;
    let member = (0..5).find(|&i| i != leader).expect("another member");
    let reads_up_to = |kind| {
        let identity = Identity {
            highest_control_kind: kind,
            ..Identity::new(name(cluster.id(member)), cluster.id(member))
        };
        cluster.node(member).host.server().identify_as(identity);
    };
    let flusher = Report {
        entry: Some(ProposedEntry::Published(ourios_wal::Published {
            proposer: *cluster.id(3).uuid().as_bytes(),
            key: "data/tenant_id=acme/f.parquet".to_owned(),
            runs: vec![ourios_wal::PublishedRun {
                seq: cut.index,
                first_index: 0,
                count: 5,
            }],
        })),
        ..report(cluster.id(3), cut)
    };
    let log = cluster.node(leader).host.log(GROUP).expect("hosted");

    reads_up_to(0x04);
    let held = propose(&cluster, leader, &flusher).await;
    assert_eq!(held, Outcome::KindUnsupported);
    assert!(log.entry(cut.index + 1).is_none(), "nothing appended");

    reads_up_to(ourios_wal::Published::KIND);
    let admitted = propose(&cluster, leader, &flusher).await;
    assert!(
        matches!(admitted, Outcome::Accepted { appended: Some(_) }),
        "{admitted:?}"
    );
    cluster.shutdown().await;
}

/// RFC 0065 §6.8's checks 2 to 4: a follower refuses as `not_leader`,
/// naming the leader; the leader refuses another replica as
/// `not_flusher` and a malformed request as `malformed`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_leader_refuses_a_follower_call_another_replica_and_a_malformed_request() {
    let (cluster, leader, cut) = proposing().await;
    let follower = (0..3).find(|&i| i != leader).expect("a follower");
    let flusher = report(cluster.id(3), cut);

    let not_leader = propose(&cluster, follower, &flusher).await;
    let not_flusher = propose(&cluster, leader, &report(cluster.id(4), cut)).await;
    let mut malformed = flusher.request(GROUP);
    malformed.entry = Some(
        Control::IdBlock {
            after: 0,
            through: 1,
        }
        .to_bytes(),
    );
    let malformed = cluster
        .peers()
        .propose(&name(cluster.id(leader)), malformed, COMMIT)
        .await;

    assert_eq!(
        not_leader,
        Outcome::NotLeader {
            leader: Some(name(cluster.id(leader)))
        }
    );
    assert_eq!(not_flusher, Outcome::NotFlusher);
    assert!(matches!(malformed, Outcome::Malformed(_)), "{malformed:?}");
    cluster.shutdown().await;
}

/// Send `report` to `to` while its proposal lock is held, run `meanwhile`,
/// then let the proposal go; what it came to.
async fn queued(
    cluster: &Cluster,
    (to, target): (usize, &Proposals),
    report: &Report,
    meanwhile: impl std::future::Future<Output = ()>,
) -> Outcome {
    let held = target.held(GROUP).await;
    let (peers, addressee, request) = (
        cluster.peers().clone(),
        name(cluster.id(to)),
        report.request(GROUP),
    );
    let waiting = tokio::spawn(async move { peers.propose(&addressee, request, COMMIT).await });
    tokio::time::sleep(Duration::from_millis(200)).await;
    meanwhile.await;
    drop(held);
    waiting.await.expect("join")
}

/// A proposal queued behind another is checked once it holds the lock: a
/// flusher assignment of another replica that commits while it waits
/// refuses it as `not_flusher`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_queued_proposal_is_refused_once_another_flusher_is_named() {
    let (cluster, leader, cut, targets) = proposing_with_targets().await;
    let other = *cluster.id(4).uuid().as_bytes();
    let reassign = async {
        let entry = GroupEntry::Control(Control::FlusherAssignment(other));
        super::propose(cluster.node(leader).raft(GROUP), entry).await;
    };

    let outcome = queued(
        &cluster,
        (leader, &targets[leader]),
        &report(cluster.id(3), cut),
        reassign,
    )
    .await;

    assert_eq!(outcome, Outcome::NotFlusher);
    cluster.shutdown().await;
}

/// RFC 0065 §6.5, §6.8: a published entry of a new kind waits for the
/// group's kind-change lock, which the steward holds while it changes the
/// learners, and checks its proposer again once it holds it: a flusher
/// assignment of another replica that commits while it waits refuses it
/// as `not_flusher`, with nothing appended.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_kind_waiting_on_a_membership_change_rechecks_its_flusher() {
    let (cluster, leader, cut, targets) = proposing_with_targets().await;
    let kinds = targets[leader].kind_changes(GROUP).expect("hosted");
    let changing = kinds.hold().await;
    let report = Report {
        entry: Some(ProposedEntry::Published(ourios_wal::Published {
            proposer: *cluster.id(3).uuid().as_bytes(),
            key: "data/tenant_id=acme/f.parquet".to_owned(),
            runs: vec![ourios_wal::PublishedRun {
                seq: cut.index,
                first_index: 0,
                count: 5,
            }],
        })),
        ..report(cluster.id(3), cut)
    };
    let (peers, addressee, request) = (
        cluster.peers().clone(),
        name(cluster.id(leader)),
        report.request(GROUP),
    );
    let waiting = tokio::spawn(async move { peers.propose(&addressee, request, COMMIT).await });
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!waiting.is_finished(), "it waits for the membership change");
    let other = *cluster.id(4).uuid().as_bytes();
    let entry = GroupEntry::Control(Control::FlusherAssignment(other));
    let reassigned = super::propose(cluster.node(leader).raft(GROUP), entry).await;
    drop(changing);

    let outcome = waiting.await.expect("join");

    assert_eq!(outcome, Outcome::NotFlusher);
    let log = cluster.node(leader).host.log(GROUP).expect("hosted");
    assert!(log.entry(reassigned + 1).is_none(), "nothing appended");
    cluster.shutdown().await;
}

/// A proposal queued on a leader that loses the group while it waits is
/// refused as `not_leader` once it holds the lock.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "superseded: since openraft 0.10.2 a retried transfer to the same target keeps the \
            first attempt's deadline, so retrying at a lagging follower no longer replaces \
            the leader; see a_queued_proposal_is_refused_once_a_caught_up_follower_takes_over"]
async fn a_queued_proposal_is_refused_once_its_leader_is_replaced() {
    let (cluster, leader, cut, targets) = proposing_with_targets().await;
    let follower = (0..3).find(|&i| i != leader).expect("a follower");
    let replace = async {
        let raft = cluster.node(leader).raft(GROUP);
        let to = cluster.id(follower);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        // A transfer to a follower not yet caught up is dropped: ask again
        // until another node leads.
        while raft.metrics().borrow_watched().current_leader == Some(cluster.id(leader)) {
            assert!(tokio::time::Instant::now() < deadline, "never replaced");
            raft.trigger().transfer_leader(to).await.expect("transfer");
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    };
    let report_only = Report {
        entry: None,
        ..report(cluster.id(3), cut)
    };

    let outcome = queued(&cluster, (leader, &targets[leader]), &report_only, replace).await;

    assert!(matches!(outcome, Outcome::NotLeader { .. }), "{outcome:?}");
    cluster.shutdown().await;
}

/// A proposal queued on a leader that loses the group while it waits is
/// refused as `not_leader` once it holds the lock. The leader hands the
/// group to a follower that holds its whole log: a lagging target drops
/// the transfer, and a retry to it keeps the first attempt's deadline.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "superseded: the transport has no TransferLeader RPC, so the transfer never reaches \
            a peer and the leader is replaced only when a follower's election timer beats the \
            transfer's expiry (#1471); see a_queued_proposal_is_refused_once_the_leader_hands_over"]
async fn a_queued_proposal_is_refused_once_a_caught_up_follower_takes_over() {
    let (cluster, leader, cut, targets) = proposing_with_targets().await;
    let follower = (0..3).find(|&i| i != leader).expect("a follower");
    let replace = async {
        let raft = cluster.node(leader).raft(GROUP);
        let to = cluster.id(follower);
        let wait = raft.wait(Some(Duration::from_secs(20)));
        wait.metrics(
            |m| {
                let matched = m
                    .replication
                    .as_ref()
                    .and_then(|r| r.get(&to).copied().flatten());
                matched.map(|id| id.index) == m.last_log_index
            },
            "the follower holds the leader's log",
        )
        .await
        .expect("caught up");
        raft.trigger().transfer_leader(to).await.expect("transfer");
        wait.metrics(
            |m| m.current_leader != Some(cluster.id(leader)),
            "another node leads",
        )
        .await
        .expect("replaced");
    };
    let report_only = Report {
        entry: None,
        ..report(cluster.id(3), cut)
    };

    let outcome = queued(&cluster, (leader, &targets[leader]), &report_only, replace).await;

    assert!(matches!(outcome, Outcome::NotLeader { .. }), "{outcome:?}");
    cluster.shutdown().await;
}

/// A proposal queued on a leader that loses the group while it waits is
/// refused as `not_leader` once it holds the lock. No production path
/// transfers leadership, so the transport has no `TransferLeader` RPC: the
/// leader starts a transfer to a follower that holds its whole log, and
/// its request is handed to every voter in process, as that RPC would.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_queued_proposal_is_refused_once_the_leader_hands_over() {
    let (cluster, leader, cut, targets) = proposing_with_targets().await;
    let follower = (0..3).find(|&i| i != leader).expect("a follower");
    let replace = async {
        let raft = cluster.node(leader).raft(GROUP);
        let to = cluster.id(follower);
        let wait = raft.wait(Some(Duration::from_secs(20)));
        let held = wait
            .metrics(
                |m| {
                    let matched = m
                        .replication
                        .as_ref()
                        .and_then(|r| r.get(&to).copied().flatten());
                    matched.map(|id| id.index) == m.last_log_index
                },
                "the follower holds the leader's log",
            )
            .await
            .expect("caught up");
        let last = held
            .replication
            .as_ref()
            .and_then(|r| r.get(&to).copied().flatten());
        raft.trigger().transfer_leader(to).await.expect("transfer");
        let request = TransferLeaderRequest::new(held.vote, to, last);
        // Only the successor can refuse. While its flushed log lags what it
        // accepted, it is asked again; once its vote has moved past the
        // request's, an election already replaced the leader and the wait
        // below confirms it.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        for voter in 0..3 {
            let raft = cluster.node(voter).raft(GROUP);
            while let Err(refused) = raft
                .handle_transfer_leader(request.clone())
                .await
                .expect("not fatal")
            {
                match refused {
                    TransferLeaderError::LogNotFlushed { .. } => {
                        assert!(tokio::time::Instant::now() < deadline, "{refused}");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                    TransferLeaderError::VoteChanged { .. } => break,
                }
            }
        }
        wait.metrics(
            |m| m.current_leader.is_some_and(|id| id != cluster.id(leader)),
            "another node leads",
        )
        .await
        .expect("replaced");
    };
    let report_only = Report {
        entry: None,
        ..report(cluster.id(3), cut)
    };

    let outcome = queued(&cluster, (leader, &targets[leader]), &report_only, replace).await;

    assert!(matches!(outcome, Outcome::NotLeader { .. }), "{outcome:?}");
    cluster.shutdown().await;
}

/// RFC 0065 §6.8: an accepted report, with or without an entry, is what
/// the leader tops the group's id blocks up from; one refused as `stale`
/// is not.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_leader_keeps_the_report_it_accepts_for_the_top_up() {
    let (cluster, leader, cut, targets) = proposing_with_targets().await;
    let reports = targets[leader].reports(GROUP).expect("hosted");
    let accepted = Report {
        unstarted: 1,
        entry: None,
        ..report(cluster.id(3), cut)
    };

    let outcome = propose(&cluster, leader, &accepted).await;

    assert_eq!(outcome, Outcome::Accepted { appended: None });
    let kept = Reported {
        proposer: cluster.id(3),
        mined: cut,
        unstarted: 1,
    };
    assert_eq!(reports.latest(), Some(kept));
    let stale = Report {
        mined: None,
        unstarted: 0,
        ..accepted
    };
    let refused = propose(&cluster, leader, &stale).await;
    assert!(matches!(refused, Outcome::Stale(_)), "{refused:?}");
    assert_eq!(reports.latest(), Some(kept), "a stale report is not kept");
    cluster.shutdown().await;
}

/// Scenario RFC0065.36, the refusal arms (§6.8): once a checkpoint has
/// committed, a published entry proposed by a replica that is not the
/// flusher, one naming a batch at or below that checkpoint, and one whose
/// runs are out of order are each refused, with nothing appended.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rfc0065_36_a_bad_published_entry_is_refused_with_nothing_appended() {
    let (cluster, leader, cut) = proposing().await;
    let Outcome::Accepted {
        appended: Some(checkpoint),
    } = propose(&cluster, leader, &report(cluster.id(3), cut)).await
    else {
        panic!("the checkpoint is appended");
    };
    applied_everywhere(&cluster, cut).await;
    let run = |seq, first_index| ourios_wal::PublishedRun {
        seq,
        first_index,
        count: 1,
    };
    let published = |proposer: usize, runs| {
        ProposedEntry::Published(ourios_wal::Published {
            proposer: *cluster.id(proposer).uuid().as_bytes(),
            key: "data/tenant_id=acme/f.parquet".to_owned(),
            runs,
        })
    };
    let by = |proposer: usize, entry| Report {
        entry: Some(entry),
        ..report(cluster.id(proposer), cut)
    };
    let log = cluster.node(leader).host.log(GROUP).expect("hosted");

    let not_flusher = propose(
        &cluster,
        leader,
        &by(4, published(4, vec![run(cut.index, 0)])),
    )
    .await;
    let below = propose(
        &cluster,
        leader,
        &by(3, published(3, vec![run(cut.index, 0)])),
    )
    .await;
    let mut out_of_order = by(3, published(3, Vec::new())).request(GROUP);
    out_of_order.entry = Some(
        Control::Published(ourios_wal::Published {
            proposer: *cluster.id(3).uuid().as_bytes(),
            key: "data/tenant_id=acme/f.parquet".to_owned(),
            runs: vec![run(cut.index, 0), run(cut.index - 1, 0)],
        })
        .to_bytes(),
    );
    let out_of_order = cluster
        .peers()
        .propose(&name(cluster.id(leader)), out_of_order, COMMIT)
        .await;

    assert_eq!(not_flusher, Outcome::NotFlusher);
    assert!(matches!(below, Outcome::Stale(_)), "{below:?}");
    assert!(
        matches!(out_of_order, Outcome::Malformed(_)),
        "{out_of_order:?}"
    );
    assert!(
        log.entry(checkpoint.index + 1).is_none(),
        "nothing appended past the checkpoint"
    );
    cluster.shutdown().await;
}
