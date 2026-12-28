//! `Erase`'s wire: what a request must hold, how a node answers each
//! refusal, how the compactor reads each answer, and a call over loopback.

use std::sync::Arc;
use std::time::Duration;

use ourios_wal::{Control, Erasure};
use tonic::{Code, Status};

use super::{
    EraseRequest, EraseTarget, Erasing, ErasingFuture, Outcome, Refusal, classify, parse, refusal,
    serve,
};
use crate::replicated::raft::cluster::{bind, serve as serve_on};
use crate::replicated::raft::codec::raft_id;
use crate::replicated::raft::state_machine::GroupSm;
use crate::replicated::raft::transport::client::CONNECT_TIMEOUT;
use crate::replicated::raft::transport::{Peers, ReplicationServer, VERSION};
use crate::replicated::raft::types::LogId;

fn erasure() -> Erasure {
    Erasure {
        request: 1_700_000_000_000_000_000,
        tenant: "acme".to_owned(),
        column: "attr.gen_ai.conversation.id".to_owned(),
        value: "c-1".to_owned(),
    }
}

fn log_id(term: u64, index: u64) -> LogId {
    raft_id(ourios_wal::RaftLogId { term, index })
}

#[test]
fn a_request_carries_its_erasure_entry() {
    let request = EraseRequest::of(9, erasure());
    assert_eq!(request.version, VERSION);
    assert_eq!(request.group, 9);
    assert_eq!(request.entry[0], 0x06);
    assert_eq!(parse(&request.entry), Ok(erasure()));
}

/// RFC 0065 §6.8 check 3: the entry is kind 0x06 with a body that decodes
/// exactly, its column `attr.` or `resource.`, within the frame cap.
#[test]
fn an_entry_that_is_no_erasure_is_malformed() {
    let mut truncated = Control::Erasure(erasure()).to_bytes();
    truncated.pop();
    let bad_column = Control::Erasure(Erasure {
        column: "conversation".to_owned(),
        ..erasure()
    })
    .to_bytes();
    let other_kind = Control::IdBlock {
        after: 0,
        through: 1,
    }
    .to_bytes();
    let oversized = vec![0x06; Control::MAX_BYTES + 1];
    for entry in [truncated, bad_column, other_kind, oversized, Vec::new()] {
        assert!(parse(&entry).is_err(), "{:?}", &entry[..entry.len().min(4)]);
    }
}

#[test]
fn each_refusal_reads_back_as_the_outcome_it_proves() {
    let read = |r: Refusal| classify(&refusal(r));
    let hint = Some("ourios-receiver-2".to_owned());
    assert_eq!(
        read(Refusal::NotLeader {
            leader: hint.clone()
        }),
        Outcome::NotLeader { leader: hint }
    );
    assert_eq!(read(Refusal::NotHosted), Outcome::NotHosted);
    assert_eq!(
        read(Refusal::Malformed("short".to_owned())),
        Outcome::Malformed("short".to_owned())
    );
    assert_eq!(read(Refusal::WrongGroup), Outcome::WrongGroup);
    assert_eq!(read(Refusal::NotPending), Outcome::NotPending);
    assert_eq!(
        read(Refusal::StoreUnavailable("down".to_owned())),
        Outcome::StoreUnavailable("down".to_owned())
    );
    assert_eq!(read(Refusal::KindUnsupported), Outcome::KindUnsupported);
    let failed = read(Refusal::Failed("lost".to_owned()));
    assert!(matches!(failed, Outcome::Uncertain(_)), "{failed:?}");
}

/// RFC 0065 §6.8: each refusal is the status code the RFC names.
#[test]
fn each_refusal_has_its_status_code() {
    for (refused, code) in [
        (Refusal::NotHosted, Code::NotFound),
        (Refusal::NotLeader { leader: None }, Code::Unavailable),
        (Refusal::Malformed(String::new()), Code::InvalidArgument),
        (Refusal::WrongGroup, Code::FailedPrecondition),
        (Refusal::NotPending, Code::FailedPrecondition),
        (Refusal::StoreUnavailable(String::new()), Code::Unavailable),
        (Refusal::KindUnsupported, Code::Unavailable),
    ] {
        assert_eq!(refusal(refused.clone()).code(), code, "{refused:?}");
    }
}

#[test]
fn an_unmarked_status_is_uncertain() {
    for code in [Code::Unavailable, Code::NotFound, Code::Internal] {
        let outcome = classify(&Status::new(code, "lost"));
        assert!(
            matches!(outcome, Outcome::Uncertain(_)),
            "{code:?}: {outcome:?}"
        );
    }
    assert_eq!(
        classify(&Status::unimplemented("no such method")),
        Outcome::NotHosted,
        "a node without Erase"
    );
}

/// A node that answers every erasure the same way, or never, checking
/// what reached it.
enum Fake {
    Answer(Result<u64, Refusal>),
    Hang,
}

impl EraseTarget for Fake {
    fn erase(&self, erasing: Erasing) -> ErasingFuture {
        assert_eq!(erasing.group, 9);
        assert_eq!(erasing.erasure, Ok(erasure()));
        match self {
            Self::Answer(answer) => {
                let answer = answer.clone().map(|index| log_id(3, index));
                Box::pin(async move { answer })
            }
            Self::Hang => Box::pin(std::future::pending()),
        }
    }
}

#[tokio::test]
async fn a_node_refuses_another_version_and_a_missing_target_as_not_hosted() {
    let stale = EraseRequest {
        version: VERSION + 1,
        ..EraseRequest::of(9, erasure())
    };
    let target: Arc<dyn EraseTarget> = Arc::new(Fake::Answer(Ok(1)));
    let refused = serve(Some(target), stale).await.expect_err("version");
    assert_eq!(classify(&refused), Outcome::NotHosted);
    assert_eq!(
        refused.code(),
        Code::FailedPrecondition,
        "a version mismatch is refused as every peer call refuses it"
    );
    let refused = serve(None, EraseRequest::of(9, erasure()))
        .await
        .expect_err("no target");
    assert_eq!(classify(&refused), Outcome::NotHosted);
}

/// A node serving `fake` on loopback, and peers that name it `n1`.
fn node(fake: Fake) -> (Peers, crate::replicated::raft::cluster::Serving) {
    let server = ReplicationServer::<GroupSm>::default();
    server.serve_erasures(Arc::new(fake));
    server.admit_erase_clients(crate::replicated::raft::transport::tail::Clients::anyone());
    let (incoming, addr) = bind();
    let peers = Peers::plaintext().with_addresses([("n1".to_owned(), addr.to_string())]);
    (peers, serve_on(server, incoming))
}

const COMMIT: Duration = Duration::from_millis(200);

#[tokio::test]
async fn an_erasure_over_loopback_reads_each_answer() {
    for (fake, expected) in [
        (
            Fake::Answer(Ok(260)),
            Outcome::Accepted {
                appended: log_id(3, 260),
            },
        ),
        (Fake::Answer(Err(Refusal::NotPending)), Outcome::NotPending),
        (Fake::Answer(Err(Refusal::WrongGroup)), Outcome::WrongGroup),
        (
            Fake::Answer(Err(Refusal::KindUnsupported)),
            Outcome::KindUnsupported,
        ),
    ] {
        let (peers, _serving) = node(fake);
        let outcome = peers
            .erase("n1", EraseRequest::of(9, erasure()), COMMIT)
            .await;
        assert_eq!(outcome, expected);
    }
}

#[tokio::test]
async fn an_erasure_that_never_answers_is_uncertain_at_its_deadline() {
    let (peers, _serving) = node(Fake::Hang);
    let started = tokio::time::Instant::now();
    let outcome = peers
        .erase("n1", EraseRequest::of(9, erasure()), COMMIT)
        .await;
    assert!(matches!(outcome, Outcome::Uncertain(_)), "{outcome:?}");
    let (elapsed, deadline) = (started.elapsed(), COMMIT + CONNECT_TIMEOUT);
    assert!(elapsed >= deadline, "gave up early: {elapsed:?}");
    assert!(
        elapsed < deadline + Duration::from_secs(2),
        "gave up late: {elapsed:?}"
    );
}

#[tokio::test]
async fn an_erasure_that_cannot_connect_was_never_sent() {
    let (incoming, addr) = bind();
    drop(incoming);
    let peers = Peers::plaintext().with_addresses([("n1".to_owned(), addr.to_string())]);
    let refused = peers
        .erase("n1", EraseRequest::of(9, erasure()), COMMIT)
        .await;
    assert!(matches!(refused, Outcome::Unreached(_)), "{refused:?}");
}
