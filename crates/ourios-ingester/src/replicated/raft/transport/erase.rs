//! `Erase` (RFC 0065 §6.8): the compactor's erasure entry (kind `0x06`,
//! §6.5) to a group's leader, which appends it once the request is
//! pending (§6.7).
//!
//! A refusal names itself in the `ourios-erase-refused` metadata of its
//! status and proves nothing was appended. Any other status, the call's
//! deadline and a lost answer are uncertain; an entry may be sent again,
//! since each moves its request's cutoff as the next one would.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use ourios_wal::{Control, Erasure};
use tonic::codegen::http::uri::PathAndQuery;
use tonic::metadata::MetadataValue;
use tonic::transport::Channel;
use tonic::{Code, Request, Status};
use tonic_prost::ProstCodec;

use super::super::types::LogId;
use super::forward::Deadlines;
use super::trace::{Call, Peer, Traced, Tracing, inject_current};
use super::wire::{MAX_MESSAGE_BYTES, WireLogId};
use super::{ERASE, VERSION};

const REFUSED: &str = "ourios-erase-refused";
const LEADER: &str = "ourios-leader";

/// One erasure entry for a group's leader.
#[derive(Clone, PartialEq, prost::Message)]
pub struct EraseRequest {
    #[prost(uint32, tag = "1")]
    pub version: u32,
    #[prost(uint32, tag = "2")]
    pub group: u32,
    /// Kind `0x06` and its body.
    #[prost(bytes = "vec", tag = "3")]
    pub entry: Vec<u8>,
}

impl Traced for EraseRequest {}

/// The entry's committed log id.
#[derive(Clone, Copy, PartialEq, Eq, prost::Message)]
pub struct EraseResponse {
    #[prost(message, optional, tag = "1")]
    pub appended: Option<WireLogId>,
}

impl EraseRequest {
    /// `erasure` for `group`.
    #[must_use]
    pub fn of(group: u32, erasure: Erasure) -> Self {
        Self {
            version: VERSION,
            group,
            entry: Control::Erasure(erasure).to_bytes(),
        }
    }
}

/// An erasure as the leader receives it: its group, and its entry or why
/// the request is malformed, which the leader refuses only after checking
/// that it hosts and leads the group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Erasing {
    pub group: u32,
    pub erasure: Result<Erasure, String>,
}

/// Why a leader refused an erasure, in §6.8's order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// It does not host the group.
    NotHosted,
    /// It does not lead the group, naming the leader it knows of.
    NotLeader { leader: Option<String> },
    /// The request is malformed.
    Malformed(String),
    /// The tenant does not route to the group.
    WrongGroup,
    /// The request's marker is not in its rows phase with this write time.
    NotPending,
    /// The store holding the marker cannot be read.
    StoreUnavailable(String),
    /// The kind gate holds kind `0x06` back: a member may not read it.
    KindUnsupported,
    /// Not a refusal: the entry may have been appended.
    Failed(String),
}

/// What an [`EraseTarget`] answers: the entry's committed log id, or why it refused.
pub type ErasingFuture = Pin<Box<dyn Future<Output = Result<LogId, Refusal>> + Send>>;

/// The node's side of `Erase`.
pub trait EraseTarget: Send + Sync + 'static {
    /// Check `erasing` and append its entry; the entry's committed log id.
    fn erase(&self, erasing: Erasing) -> ErasingFuture;
}

/// Serve one `Erase` call with `target`, the node's groups.
pub(super) async fn serve(
    target: Option<Arc<dyn EraseTarget>>,
    request: EraseRequest,
) -> Result<EraseResponse, Status> {
    if request.version != VERSION {
        let message = format!("peer protocol version {} is not {VERSION}", request.version);
        return Err(refused(Status::failed_precondition(message), "not_hosted"));
    }
    let Some(target) = target else {
        return Err(refusal(Refusal::NotHosted));
    };
    let erasing = Erasing {
        group: request.group,
        erasure: parse(&request.entry),
    };
    match target.erase(erasing).await {
        Ok(appended) => Ok(EraseResponse {
            appended: Some(WireLogId::from(&appended)),
        }),
        Err(refused) => Err(refusal(refused)),
    }
}

/// The erasure `entry` holds, or why it is malformed: check 3.
fn parse(entry: &[u8]) -> Result<Erasure, String> {
    if entry.len() > Control::MAX_BYTES {
        return Err(format!(
            "an entry of {} bytes exceeds the WAL frame cap",
            entry.len()
        ));
    }
    match Control::from_bytes(entry) {
        Ok(Control::Erasure(erasure)) => Ok(erasure),
        Ok(other) => Err(format!("a control entry of kind {:#04x}", other.kind())),
        Err(e) => Err(format!("an entry that does not decode: {e}")),
    }
}

fn refused(mut status: Status, why: &'static str) -> Status {
    status
        .metadata_mut()
        .insert(REFUSED, MetadataValue::from_static(why));
    status
}

fn refusal(refusal: Refusal) -> Status {
    match refusal {
        Refusal::NotHosted => refused(
            Status::not_found("the group is not hosted here"),
            "not_hosted",
        ),
        Refusal::NotLeader { leader } => {
            let mut status = refused(Status::unavailable("not the group's leader"), "not_leader");
            if let Some(hint) = leader.and_then(|l| MetadataValue::try_from(l).ok()) {
                status.metadata_mut().insert(LEADER, hint);
            }
            status
        }
        Refusal::Malformed(why) => refused(Status::invalid_argument(why), "malformed"),
        Refusal::WrongGroup => refused(
            Status::failed_precondition("the tenant does not route to the group"),
            "wrong_group",
        ),
        Refusal::NotPending => refused(
            Status::failed_precondition("the request is not pending in its rows phase"),
            "not_pending",
        ),
        Refusal::StoreUnavailable(why) => refused(Status::unavailable(why), "store_unavailable"),
        Refusal::KindUnsupported => refused(
            Status::unavailable("a member may not read the erasure kind yet"),
            "kind_unsupported",
        ),
        Refusal::Failed(why) => Status::unavailable(why),
    }
}

/// What an erasure sent to one node came to, as the compactor sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Committed at the log id given.
    Accepted { appended: LogId },
    /// The node does not lead the group, naming the leader it knows of.
    NotLeader { leader: Option<String> },
    /// The node does not host the group.
    NotHosted,
    /// The caller's certificate names no identity in the node's
    /// `erase_clients`: nothing was appended.
    Denied,
    /// The call was never sent.
    Unreached(String),
    /// The leader found the request malformed, a defect.
    Malformed(String),
    /// The tenant does not route to the group.
    WrongGroup,
    /// The request is no longer pending: nothing more is appended for it.
    NotPending,
    /// The leader could not read the request's marker.
    StoreUnavailable(String),
    /// The kind gate holds the erasure kind back, as a rolling upgrade
    /// does: nothing was appended.
    KindUnsupported,
    /// The entry may have committed; it may be sent again.
    Uncertain(String),
}

/// Read a refused call's status as the outcome it proves.
fn classify(status: &Status) -> Outcome {
    let metadata = status.metadata();
    let text = |key| metadata.get(key).and_then(|v| v.to_str().ok());
    let message = || status.message().to_owned();
    match (text(REFUSED), status.code()) {
        (Some("not_leader"), _) => Outcome::NotLeader {
            leader: text(LEADER).map(str::to_owned),
        },
        (Some("not_hosted"), _) | (None, Code::Unimplemented) => Outcome::NotHosted,
        (None, Code::PermissionDenied) => Outcome::Denied,
        (Some("malformed"), _) => Outcome::Malformed(message()),
        (Some("wrong_group"), _) => Outcome::WrongGroup,
        (Some("not_pending"), _) => Outcome::NotPending,
        (Some("store_unavailable"), _) => Outcome::StoreUnavailable(message()),
        (Some("kind_unsupported"), _) => Outcome::KindUnsupported,
        _ => Outcome::Uncertain(message()),
    }
}

/// Send `request` to `addr` over `channel`, under its gRPC client span.
pub(super) async fn traced_call(
    channel: Channel,
    (addr, tracing): (&str, Tracing),
    request: EraseRequest,
    deadlines: Deadlines,
) -> Outcome {
    let trace = Call::client(tracing, ERASE, Peer::parse(addr), true);
    let (outcome, code) =
        tracing::Instrument::instrument(call(channel, request, deadlines), trace.span()).await;
    trace.finish(code);
    outcome
}

/// Send `request` over `channel`, bounded as a forwarded call is: the
/// connect timeout, then the commit timeout plus the connect timeout.
async fn call(channel: Channel, request: EraseRequest, deadlines: Deadlines) -> (Outcome, Code) {
    let Deadlines {
        connect: connect_timeout,
        commit: commit_timeout,
    } = deadlines;
    let mut grpc = tonic::client::Grpc::new(channel)
        .max_decoding_message_size(MAX_MESSAGE_BYTES)
        .max_encoding_message_size(MAX_MESSAGE_BYTES);
    match tokio::time::timeout(connect_timeout, grpc.ready()).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => return (Outcome::Unreached(e.to_string()), Code::Unavailable),
        Err(_) => {
            let late = Outcome::Unreached("the channel was not ready in time".to_owned());
            return (late, Code::DeadlineExceeded);
        }
    }
    let deadline = commit_timeout + connect_timeout;
    let mut request = Request::new(request);
    inject_current(&mut request);
    request.set_timeout(deadline + connect_timeout);
    let codec = ProstCodec::<EraseRequest, EraseResponse>::default();
    let answer = grpc.unary(request, PathAndQuery::from_static(ERASE), codec);
    match tokio::time::timeout(deadline, answer).await {
        Ok(Ok(response)) => match response.into_inner().appended {
            Some(appended) => (
                Outcome::Accepted {
                    appended: LogId::from(appended),
                },
                Code::Ok,
            ),
            None => (
                Outcome::Uncertain("an acceptance without its log id".to_owned()),
                Code::Ok,
            ),
        },
        Ok(Err(status)) if super::connect::never_sent(&status) => (
            Outcome::Unreached(status.message().to_owned()),
            status.code(),
        ),
        Ok(Err(status)) => (classify(&status), status.code()),
        Err(_) => (
            Outcome::Uncertain("no answer by the deadline".to_owned()),
            Code::DeadlineExceeded,
        ),
    }
}

#[cfg(test)]
mod tests;
