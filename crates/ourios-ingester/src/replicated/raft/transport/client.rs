//! The peer client: `openraft`'s network for one group, over a channel per
//! peer address that every group on the node shares.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::io;
use std::ops::ControlFlow;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use futures_util::{Stream, StreamExt as _};
use openraft::OptionalSend;
use openraft::base::{BoxFuture, BoxStream};
use openraft::errors::{
    NetworkError, RPCError, ReplicationClosed, StreamingError, Timeout, Unreachable,
};
use openraft::network::{RPCOption, RPCTypes, RaftNetworkFactory, v2::RaftNetworkV2};
use openraft::raft::{
    AppendEntriesRequest, AppendError, AppendResult, SnapshotResponse, VoteRequest, VoteResponse,
};
use openraft::type_config::alias::SnapshotOf;
use ourios_serving::tls::TlsSettings;
#[cfg(test)]
use ourios_serving::tls_reload::ReloadingClientConfig;
use ourios_serving::tls_reload::reloading_client_config;
use ourios_serving::tls_serve::LISTENER_REPLICATION;
use tokio::sync::oneshot;
use tokio::time::Instant;
use tonic::codegen::http::uri::PathAndQuery;
use tonic::transport::{Channel, Endpoint};
use tonic::{Code, Request, Status, Streaming};
use tonic_prost::ProstCodec;
use tracing::Instrument as _;

use super::super::snapshot_record::GroupState;
use super::super::types::{NodeId, RaftTypes, Vote};
#[cfg(test)]
use super::connect::PlainConnector;
use super::connect::TlsConnector;
use super::erase;
use super::forward;
use super::identify::{self, IdentifyError, Identity};
use super::links::{Link, Links};
use super::propose;
use super::read_index;
use super::tail;
use super::trace::{
    Call, CallDuration, Carried, Peer, StreamCall, Traced, Tracing, inject_current,
};
use super::wire::{
    AppendRequest, AppendResponse, MAX_MESSAGE_BYTES, Malformed, Pieces, Recipient, Reply,
    SnapshotRequest, StreamAppendResponse, WireSnapshotResponse, WireVoteRequest, WireVoteResponse,
    append_result,
};
use super::{APPEND, INSTALL_SNAPSHOT, PRE_VOTE, STREAM_APPEND, VERSION, VOTE};

type RpcError = RPCError<RaftTypes>;

/// How long a channel waits to connect, TLS handshake included: an RPC's
/// own timeout does not end the channel's connection attempt, so a peer
/// that accepts TCP and never answers the handshake would stall it.
pub(super) const CONNECT_TIMEOUT: Duration = Duration::from_secs(1);

/// How a pool's channels reach their peers.
#[derive(Clone)]
enum Security {
    #[cfg(test)]
    Plaintext,
    MutualTls(TlsConnector),
}

/// One lazily connected channel per peer address. Clones share the pool.
///
/// A peer is named by its `node_id`, each member's node data in a
/// group's membership (§6.1), and reached at the address the
/// configuration pairs with that `node_id`.
#[derive(Clone)]
pub struct Peers {
    addresses: Arc<HashMap<String, String>>,
    channels: Arc<Mutex<HashMap<String, Channel>>>,
    pub(super) links: Links,
    tracing: Tracing,
    /// Where the tail calls' durations are recorded (RFC 0065 §6.9).
    tail_duration: CallDuration,
    security: Security,
}

impl Peers {
    /// The pool for peers reached over mutual TLS (RFC 0065 §6.8): each
    /// channel presents `settings`' certificate and accepts a peer whose
    /// certificate `settings.client_ca_file` signed for the host its
    /// address names.
    ///
    /// # Errors
    ///
    /// Whatever [`TlsSettings::client_config`] reports, naming the path.
    /// With `settings.reload_interval` set, the certificate follows its
    /// files as the replication listener's does, so it must be called on
    /// a Tokio runtime.
    pub fn mutual_tls(settings: &TlsSettings) -> Result<Self, String> {
        let config = reloading_client_config(settings, LISTENER_REPLICATION)?;
        Ok(Self::secured(Security::MutualTls(TlsConnector(config))))
    }

    #[cfg(test)]
    pub(super) fn from_client_config(config: rustls::ClientConfig) -> Self {
        let config = ReloadingClientConfig::fixed(config);
        Self::secured(Security::MutualTls(TlsConnector(config)))
    }

    fn secured(security: Security) -> Self {
        Self {
            addresses: Arc::default(),
            channels: Arc::default(),
            links: Links::new(),
            tracing: Tracing::default(),
            tail_duration: CallDuration::default(),
            security,
        }
    }

    /// The pool with each `(node_id, host:port)` pair added, the
    /// `peers` and `tail_peers` entries.
    #[must_use]
    pub fn with_addresses(mut self, addresses: impl IntoIterator<Item = (String, String)>) -> Self {
        Arc::make_mut(&mut self.addresses).extend(addresses);
        self
    }

    /// The pool for plaintext peers.
    #[cfg(test)]
    #[must_use]
    pub fn plaintext() -> Self {
        Self::secured(Security::Plaintext)
    }

    #[cfg(test)]
    pub(super) fn traced_by(tracing: Tracing) -> Self {
        Self {
            tracing,
            ..Self::plaintext()
        }
    }

    /// The pool, its tail calls measured on `meter`.
    #[cfg(test)]
    pub(super) fn timed_by(self, meter: &opentelemetry::metrics::Meter) -> Self {
        Self {
            tail_duration: CallDuration::on(meter),
            ..self
        }
    }

    /// The network `openraft` uses for `group` on the node `id`.
    #[must_use]
    pub fn network(&self, id: NodeId, group: u32) -> GroupNetwork {
        GroupNetwork {
            id,
            group,
            peers: self.clone(),
        }
    }

    /// Forward `request` to the node named `node_id` (RFC 0065 §6.8), whose
    /// answer must come within `commit_timeout` plus the connect timeout
    /// once the call is sent.
    pub async fn forward(
        &self,
        node_id: &str,
        request: forward::ForwardRequest,
        commit_timeout: Duration,
    ) -> forward::Outcome {
        let (addr, channel) = self.resolve(node_id);
        let channel = match channel {
            Ok(channel) => channel,
            Err(e) => return forward::Outcome::Unreached(e.to_string()),
        };
        let deadlines = forward::Deadlines {
            connect: CONNECT_TIMEOUT,
            commit: commit_timeout,
        };
        forward::traced_call(channel, (&addr, self.tracing.clone()), request, deadlines).await
    }

    /// Propose `request` to the node named `node_id` (RFC 0065 §6.8),
    /// bounded as a forwarded call is.
    pub async fn propose(
        &self,
        node_id: &str,
        request: propose::ProposeRequest,
        commit_timeout: Duration,
    ) -> propose::Outcome {
        let (addr, channel) = self.resolve(node_id);
        let channel = match channel {
            Ok(channel) => channel,
            Err(e) => return propose::Outcome::Unreached(e.to_string()),
        };
        let deadlines = forward::Deadlines {
            connect: CONNECT_TIMEOUT,
            commit: commit_timeout,
        };
        propose::traced_call(channel, (&addr, self.tracing.clone()), request, deadlines).await
    }

    /// Send `request`, an erasure entry, to the node named `node_id`
    /// (RFC 0065 §6.8), bounded as a forwarded call is.
    pub async fn erase(
        &self,
        node_id: &str,
        request: erase::EraseRequest,
        commit_timeout: Duration,
    ) -> erase::Outcome {
        let (addr, channel) = self.resolve(node_id);
        let channel = match channel {
            Ok(channel) => channel,
            Err(e) => return erase::Outcome::Unreached(e.to_string()),
        };
        let deadlines = forward::Deadlines {
            connect: CONNECT_TIMEOUT,
            commit: commit_timeout,
        };
        erase::traced_call(channel, (&addr, self.tracing.clone()), request, deadlines).await
    }

    /// Ask the node named `node_id` for `group`'s quorum-confirmed read
    /// point (RFC 0065 §6.7), within `patience`.
    pub async fn read_index(
        &self,
        node_id: &str,
        group: u32,
        patience: Duration,
    ) -> read_index::Outcome {
        let (addr, channel) = self.resolve(node_id);
        let channel = match channel {
            Ok(channel) => channel,
            Err(e) => return read_index::Outcome::Unreached(e.to_string()),
        };
        let request = read_index::ReadIndexRequest {
            version: VERSION,
            group,
        };
        read_index::traced_call(channel, (&addr, self.tracing.clone()), request, patience).await
    }

    /// Ask the tail replica named `node_id` for `query` (RFC 0065 §6.7),
    /// within `patience`: a read point with its published keys, or a page
    /// of rows.
    pub async fn tail<Q: tail::TailCall>(
        &self,
        node_id: &str,
        query: Q,
        patience: Duration,
    ) -> tail::Outcome<Q::Answer> {
        let (reach, tracing) = self.reach(node_id);
        tail::traced((reach, tracing, &self.tail_duration), &query, patience).await
    }

    /// The address of and a channel to `node_id`, or why it cannot be
    /// reached and its configured address, with the tracing its calls
    /// record under.
    fn reach(&self, node_id: &str) -> (tail::Reach, Tracing) {
        let configured = self.addresses.contains_key(node_id);
        let (addr, channel) = self.resolve(node_id);
        let reach = match channel {
            Ok(channel) => Ok((addr, channel)),
            Err(e) => Err((configured.then_some(addr), e.to_string())),
        };
        (reach, self.tracing.clone())
    }

    /// Ask the peer configured as `node_id` who it is (RFC 0065 §6.8),
    /// within `timeout`.
    ///
    /// # Errors
    ///
    /// [`IdentifyError::Unanswered`] when it could not be asked or did not
    /// answer; [`IdentifyError::Mismatched`] when it answered for another
    /// `node_id` or with a malformed identity.
    pub async fn identify(
        &self,
        node_id: &str,
        timeout: Duration,
    ) -> Result<Identity, IdentifyError> {
        let (addr, channel) = self.resolve(node_id);
        let channel = channel.map_err(|e| IdentifyError::Unanswered(e.to_string()))?;
        identify::call(channel, (node_id, &addr, self.tracing.clone()), timeout).await
    }

    /// The address `node_id` is reached at, and its channel: a peer
    /// with no configured address cannot be reached.
    pub(super) fn resolve(
        &self,
        node_id: &str,
    ) -> (String, Result<Channel, Unreachable<RaftTypes>>) {
        let Some(addr) = self.addresses.get(node_id) else {
            let unknown = io::Error::new(
                io::ErrorKind::NotFound,
                format!("no address is configured for the peer {node_id:?}"),
            );
            return (node_id.to_owned(), Err(Unreachable::new(&unknown)));
        };
        let channel = self.channel(addr).map_err(|e| Unreachable::new(&e));
        (addr.clone(), channel)
    }

    fn channel(&self, addr: &str) -> Result<Channel, tonic::transport::Error> {
        let mut channels = self.channels.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(channel) = channels.get(addr) {
            return Ok(channel.clone());
        }
        // `http` even over TLS: the connector encrypts, and tonic refuses an
        // `https` endpoint whose TLS it does not configure itself.
        let endpoint =
            Endpoint::from_shared(format!("http://{addr}"))?.connect_timeout(CONNECT_TIMEOUT);
        let channel = match &self.security {
            #[cfg(test)]
            Security::Plaintext => endpoint.connect_with_connector_lazy(PlainConnector),
            Security::MutualTls(connector) => {
                endpoint.connect_with_connector_lazy(connector.clone())
            }
        };
        channels.insert(addr.to_owned(), channel.clone());
        Ok(channel)
    }
}

/// `openraft`'s network factory for one group.
pub struct GroupNetwork {
    id: NodeId,
    group: u32,
    peers: Peers,
}

impl RaftNetworkFactory<RaftTypes> for GroupNetwork {
    type Network = PeerClient;

    // The trait is async; the channel connects lazily, on first use.
    #[allow(clippy::unused_async_trait_impl)]
    async fn new_client(&mut self, target: NodeId, node: &String) -> PeerClient {
        let (addr, channel) = self.peers.resolve(node);
        PeerClient {
            id: self.id,
            to: Recipient {
                group: self.group,
                node: target,
            },
            addr,
            channel,
            links: self.peers.links.clone(),
            tracing: self.peers.tracing.clone(),
        }
    }
}

/// One group's connection to one peer.
pub struct PeerClient {
    id: NodeId,
    to: Recipient,
    addr: String,
    /// A peer with no configured address, or one that does not parse,
    /// cannot be reached.
    channel: Result<Channel, Unreachable<RaftTypes>>,
    links: Links,
    tracing: Tracing,
}

fn network(e: &Malformed) -> RpcError {
    RPCError::Network(NetworkError::new(e))
}

/// One method of the service and the RPC kind `openraft` names it by.
#[derive(Clone, Copy)]
struct Rpc {
    path: &'static str,
    action: RPCTypes,
}

const APPEND_RPC: Rpc = Rpc {
    path: APPEND,
    action: RPCTypes::AppendEntries,
};
const VOTE_RPC: Rpc = Rpc {
    path: VOTE,
    action: RPCTypes::Vote,
};
const PRE_VOTE_RPC: Rpc = Rpc {
    path: PRE_VOTE,
    action: RPCTypes::Vote,
};
const INSTALL_SNAPSHOT_RPC: Rpc = Rpc {
    path: INSTALL_SNAPSHOT,
    action: RPCTypes::InstallSnapshot,
};

impl PeerClient {
    /// Encode, call, and decode the reply as `openraft`'s type.
    async fn exchange<Req, Resp>(
        &self,
        rpc: Rpc,
        request: Result<Req, Malformed>,
        option: &RPCOption,
    ) -> Result<Resp::Raft, RpcError>
    where
        Req: prost::Message + Traced + Send + 'static,
        Resp: Reply + prost::Message + Default + Send + 'static,
    {
        let request = request.map_err(|e| network(&e))?;
        let response: Resp = self.call(rpc, request, option).await?;
        response.into_raft().map_err(|e| network(&e))
    }

    async fn call<Req, Resp>(
        &self,
        rpc: Rpc,
        message: Req,
        option: &RPCOption,
    ) -> Result<Resp, RpcError>
    where
        Req: prost::Message + Traced + Send + 'static,
        Resp: prost::Message + Default + Send + 'static,
    {
        let ttl = option.soft_ttl();
        let channel = self.reach(rpc.action, ttl)?;
        let peer = Peer::parse(&self.addr);
        let trace = Call::client(self.tracing.clone(), rpc.path, peer, message.traced());
        let call = async move {
            let mut grpc = tonic::client::Grpc::new(channel)
                .max_decoding_message_size(MAX_MESSAGE_BYTES)
                .max_encoding_message_size(MAX_MESSAGE_BYTES);
            grpc.ready()
                .await
                .map_err(|e| Status::unavailable(e.to_string()))?;
            let mut request = Request::new(message);
            inject_current(&mut request);
            request.set_timeout(ttl);
            let codec = ProstCodec::<Req, Resp>::default();
            grpc.unary(request, PathAndQuery::from_static(rpc.path), codec)
                .await
        };
        let result = tokio::time::timeout(ttl, call)
            .instrument(trace.span())
            .await
            .unwrap_or_else(|_| Err(Status::deadline_exceeded("peer RPC timed out")))
            .and_then(|response| self.link().check().map(|()| response));
        trace.finish(result.as_ref().map_or_else(Status::code, |_| Code::Ok));
        result
            .map(tonic::Response::into_inner)
            .map_err(|status| self.rpc_error(&status, rpc.action, ttl))
    }

    fn link(&self) -> Link {
        Link {
            links: self.links.clone(),
            from: self.id,
            to: self.to.node,
        }
    }

    fn reach(&self, action: RPCTypes, ttl: Duration) -> Result<Channel, RpcError> {
        let channel = self.channel.clone()?;
        self.link()
            .check()
            .map_err(|status| self.rpc_error(&status, action, ttl))?;
        Ok(channel)
    }

    /// Transport failures, a version the peer refuses, a group or replica
    /// it does not host, and a message over a size limit (a peer whose
    /// limit differs, until it is upgraded) are all an unreachable peer,
    /// which `openraft` backs off from; anything else is a network error
    /// it retries sooner.
    fn rpc_error(&self, status: &Status, action: RPCTypes, ttl: Duration) -> RpcError {
        match status.code() {
            Code::DeadlineExceeded => RPCError::Timeout(Timeout {
                action,
                id: self.id,
                target: self.to.node,
                timeout: ttl,
            }),
            Code::Unavailable
            | Code::FailedPrecondition
            | Code::NotFound
            | Code::Unimplemented
            | Code::OutOfRange
            | Code::ResourceExhausted => RPCError::Unreachable(Unreachable::new(status)),
            _ if super::connect::refused_by_tls(status) => {
                RPCError::Unreachable(Unreachable::new(status))
            }
            _ => RPCError::Network(NetworkError::new(status)),
        }
    }
}

fn streaming(e: RpcError) -> StreamingError<RaftTypes> {
    match e {
        RPCError::Timeout(e) => StreamingError::Timeout(e),
        RPCError::Unreachable(e) => StreamingError::Unreachable(e),
        RPCError::Network(e) => StreamingError::Network(e),
        RPCError::RemoteError(e) => match e.source {},
    }
}

type Answer = Result<AppendResult<RaftTypes>, RpcError>;

impl PeerClient {
    /// Open `StreamAppend` with `input` as its messages. The soft TTL
    /// bounds the opening and then each wait for an answer; the stream
    /// itself lives as long as `openraft` keeps it.
    ///
    /// The opening waits for `input`'s first append before its deadline
    /// starts: `openraft` holds that append back for as long as it backs
    /// off from the peer, longer than the soft TTL, and the server opens
    /// its answers only on a first message.
    async fn open_stream<S>(
        &self,
        mut input: S,
        option: RPCOption,
    ) -> Result<BoxStream<'_, Answer>, RpcError>
    where
        S: Stream<Item = AppendEntriesRequest<RaftTypes>> + OptionalSend + Unpin + 'static,
    {
        let Some(first) = input.next().await else {
            return Ok(Box::pin(futures_util::stream::empty()));
        };
        // After the first append: `openraft` backs off while producing it,
        // so a peer that cannot be reached is retried at that pace.
        let ttl = option.soft_ttl();
        let channel = self.reach(RPCTypes::AppendEntries, ttl)?;
        let input = futures_util::stream::iter([first]).chain(input);
        let peer = Peer::parse(&self.addr);
        let mut call = StreamCall::client(self.tracing.clone(), STREAM_APPEND, peer);
        let sent = Arc::new(Sent {
            unanswered: Mutex::default(),
            refused: Mutex::default(),
            carried: call.carried(),
            link: self.link(),
        });
        let (release, released) = oneshot::channel();
        let requests = outbound(self.to, input, Arc::clone(&sent), released);
        let open = async move {
            let mut grpc = tonic::client::Grpc::new(channel)
                .max_decoding_message_size(MAX_MESSAGE_BYTES)
                .max_encoding_message_size(MAX_MESSAGE_BYTES);
            grpc.ready()
                .await
                .map_err(|e| Status::unavailable(e.to_string()))?;
            let codec = ProstCodec::<AppendRequest, StreamAppendResponse>::default();
            let path = PathAndQuery::from_static(STREAM_APPEND);
            grpc.streaming(Request::new(requests), path, codec).await
        };
        let opened = tokio::time::timeout(ttl, open)
            .await
            .unwrap_or_else(|_| Err(Status::deadline_exceeded("peer stream did not open")));
        match opened {
            Ok(response) => {
                let replies = Replies {
                    client: self,
                    incoming: response.into_inner(),
                    sent,
                    call,
                    ttl,
                    progress: Instant::now(),
                    _release: release,
                };
                let answers = futures_util::stream::unfold(Some(replies), |replies| async move {
                    replies?.next().await
                });
                Ok(Box::pin(answers))
            }
            Err(status) => {
                call.end(status.code());
                Err(self.rpc_error(&status, RPCTypes::AppendEntries, ttl))
            }
        }
    }
}

/// What a stream's writer leaves its reader: when each unanswered
/// message went out, oldest first, and why it stopped writing early.
struct Sent {
    unanswered: Mutex<VecDeque<Instant>>,
    refused: Mutex<Option<Malformed>>,
    carried: Carried,
    /// Checked before each message goes out and as each answer comes in.
    link: Link,
}

impl Sent {
    fn unanswered(&self) -> std::sync::MutexGuard<'_, VecDeque<Instant>> {
        self.unanswered
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn refused(&self) -> Option<Malformed> {
        self.refused
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }

    fn refuse(&self, e: Malformed) {
        *self.refused.lock().unwrap_or_else(PoisonError::into_inner) = Some(e);
    }
}

/// `openraft`'s appends as messages, each split to fit
/// [`MAX_MESSAGE_BYTES`]: the follower answers each piece, and each
/// answer stays within the append it came from.
struct Outbound<S> {
    input: S,
    to: Recipient,
    /// The append being sent, encoded a piece at a time as the stream
    /// takes them.
    pieces: Option<Pieces<AppendEntriesRequest<RaftTypes>>>,
    sent: Arc<Sent>,
    /// Resolves when the replies drop: the stream stays open while its
    /// requests live, and `openraft` may hold its input open and idle.
    /// Checked before each piece too, so a cancelled split append is not
    /// sent to the end.
    released: oneshot::Receiver<()>,
}

impl<S> Outbound<S>
where
    S: Stream<Item = AppendEntriesRequest<RaftTypes>> + Unpin,
{
    async fn next(mut self) -> Option<(AppendRequest, Self)> {
        loop {
            match self.next_piece() {
                ControlFlow::Break(()) => return None,
                ControlFlow::Continue(Some(Ok(_))) if self.sent.link.check().is_err() => {
                    return None;
                }
                ControlFlow::Continue(Some(Ok(piece))) => {
                    self.sent.carried.note(&piece);
                    self.sent.unanswered().push_back(Instant::now());
                    return Some((piece, self));
                }
                ControlFlow::Continue(Some(Err(e))) => {
                    self.sent.refuse(e);
                    return None;
                }
                // Every piece is sent: free the append's entries before
                // waiting, possibly long, for the next one.
                ControlFlow::Continue(None) => self.pieces = None,
            }
            let rpc = tokio::select! {
                rpc = self.input.next() => rpc?,
                _ = &mut self.released => return None,
            };
            self.pieces = Some(Pieces::new(self.to, rpc));
        }
    }
}

impl<S> Outbound<S> {
    /// The append's next piece, `None` once all are taken; `Break`, with
    /// nothing encoded, once the replies have dropped.
    fn next_piece(&mut self) -> ControlFlow<(), Option<Result<AppendRequest, Malformed>>> {
        match self.released.try_recv() {
            Err(oneshot::error::TryRecvError::Empty) => {
                ControlFlow::Continue(self.pieces.as_mut().and_then(Iterator::next))
            }
            _ => ControlFlow::Break(()),
        }
    }
}

fn outbound<S>(
    to: Recipient,
    input: S,
    sent: Arc<Sent>,
    released: oneshot::Receiver<()>,
) -> impl Stream<Item = AppendRequest> + Send + 'static
where
    S: Stream<Item = AppendEntriesRequest<RaftTypes>> + OptionalSend + Unpin + 'static,
{
    let outbound = Outbound {
        input,
        to,
        pieces: None,
        sent,
        released,
    };
    futures_util::stream::unfold(outbound, Outbound::next)
}

/// The follower's answers to a stream, ending after the first that ends
/// replication or fails.
struct Replies<'s> {
    client: &'s PeerClient,
    incoming: Streaming<StreamAppendResponse>,
    sent: Arc<Sent>,
    call: StreamCall<'s>,
    ttl: Duration,
    /// When the stream last made progress: opened, or answered.
    progress: Instant,
    _release: oneshot::Sender<()>,
}

impl Replies<'_> {
    async fn next(mut self) -> Option<(Answer, Option<Self>)> {
        let answer = match self.reply().await {
            Ok(Some(reply)) => reply
                .into_raft()
                .map(|result| result.map_err(AppendError::from))
                .map_err(|e| Status::internal(e.to_string())),
            Ok(None) => Err(self.unfinished()?),
            Err(status) => Err(status),
        };
        match answer {
            Ok(Ok(matched)) => Some((Ok(Ok(matched)), Some(self))),
            Ok(ended) => {
                self.call.end(Code::Ok);
                Some((Ok(ended), None))
            }
            Err(status) => {
                self.call.end(status.code());
                let action = RPCTypes::AppendEntries;
                Some((Err(self.client.rpc_error(&status, action, self.ttl)), None))
            }
        }
    }

    /// Why a stream the follower closed is unfinished, if it is: a cut
    /// link, a message this end could not encode, or messages left
    /// unanswered.
    fn unfinished(&mut self) -> Option<Status> {
        if let Err(cut) = self.sent.link.check() {
            return Some(cut);
        }
        if let Some(e) = self.sent.refused() {
            return Some(Status::internal(e.to_string()));
        }
        if self.sent.unanswered().is_empty() {
            self.call.end(Code::Ok);
            return None;
        }
        Some(Status::internal("the peer closed the stream unanswered"))
    }

    /// The next reply, due `ttl` after the oldest unanswered message went
    /// out or the last progress, whichever is later. An idle stream, with
    /// nothing unanswered, waits as long as it stays idle.
    async fn reply(&mut self) -> Result<Option<StreamAppendResponse>, Status> {
        loop {
            let oldest = self.sent.unanswered().front().copied();
            let due = oldest.map(|sent| sent.max(self.progress) + self.ttl);
            let wake = due.unwrap_or_else(|| Instant::now() + self.ttl);
            match tokio::time::timeout_at(wake, self.incoming.message()).await {
                Ok(reply) => {
                    self.sent.link.check()?;
                    if matches!(reply, Ok(Some(_))) {
                        self.sent.unanswered().pop_front();
                        self.progress = Instant::now();
                    }
                    return reply;
                }
                Err(_) if due.is_some() => {
                    return Err(Status::deadline_exceeded("peer stopped answering"));
                }
                Err(_) => {}
            }
        }
    }
}

impl RaftNetworkV2<RaftTypes> for PeerClient {
    type SnapshotData = GroupState;

    /// Pipelined: messages go out as `openraft` yields them, without
    /// waiting for answers, and the follower answers them in order.
    fn stream_append<S>(
        &mut self,
        input: S,
        option: RPCOption,
    ) -> BoxFuture<'_, Result<BoxStream<'_, Answer>, RpcError>>
    where
        S: Stream<Item = AppendEntriesRequest<RaftTypes>> + OptionalSend + Unpin + 'static,
    {
        Box::pin(self.open_stream(input, option))
    }

    async fn append_entries(
        &mut self,
        rpc: AppendEntriesRequest<RaftTypes>,
        option: RPCOption,
    ) -> Result<AppendResult<RaftTypes>, RpcError> {
        let (request, cut) = AppendRequest::bounded(self.to, &rpc).map_err(|e| network(&e))?;
        let response = self
            .exchange::<_, AppendResponse>(APPEND_RPC, Ok(request), &option)
            .await?;
        let last = cut.or_else(|| rpc.last_log_id());
        append_result(&response, rpc.prev_log_id, last).map_err(|e| network(&e))
    }

    async fn vote(
        &mut self,
        rpc: VoteRequest<RaftTypes>,
        option: RPCOption,
    ) -> Result<VoteResponse<RaftTypes>, RpcError> {
        let request = Ok(WireVoteRequest::new(self.to, &rpc));
        self.exchange::<_, WireVoteResponse>(VOTE_RPC, request, &option)
            .await
    }

    async fn pre_vote(
        &mut self,
        rpc: VoteRequest<RaftTypes>,
        option: RPCOption,
    ) -> Result<VoteResponse<RaftTypes>, RpcError> {
        let request = Ok(WireVoteRequest::new(self.to, &rpc));
        self.exchange::<_, WireVoteResponse>(PRE_VOTE_RPC, request, &option)
            .await
    }

    // @codescene(disable:"Excess Number of Function Arguments")
    // The arguments are `RaftNetworkV2::full_snapshot`'s signature.
    async fn full_snapshot(
        &mut self,
        vote: Vote,
        snapshot: SnapshotOf<RaftTypes, GroupState>,
        cancel: impl Future<Output = ReplicationClosed> + Send + 'static,
        option: RPCOption,
    ) -> Result<SnapshotResponse<RaftTypes>, StreamingError<RaftTypes>> {
        let request = SnapshotRequest::new(self.to, &vote, snapshot);
        let install =
            self.exchange::<_, WireSnapshotResponse>(INSTALL_SNAPSHOT_RPC, request, &option);
        tokio::select! {
            closed = cancel => Err(StreamingError::Closed(closed)),
            response = install => response.map_err(streaming),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::types::{Entry, TenantBatchBytes};
    use super::super::wire::WireLogId;
    use super::*;

    fn client() -> PeerClient {
        PeerClient {
            id: NodeId::from(1),
            to: Recipient {
                group: 0,
                node: NodeId::from(2),
            },
            addr: "127.0.0.1:1".to_owned(),
            channel: Err(Unreachable::new(&Status::unavailable("unused"))),
            links: Links::default(),
            tracing: Tracing::default(),
        }
    }

    fn mapped(code: Code) -> RpcError {
        let ttl = Duration::from_millis(50);
        client().rpc_error(&Status::new(code, "refused"), RPCTypes::Vote, ttl)
    }

    #[test]
    fn a_refused_version_or_group_is_an_unreachable_peer() {
        for code in [
            Code::FailedPrecondition,
            Code::NotFound,
            Code::Unavailable,
            Code::Unimplemented,
            Code::OutOfRange,
            Code::ResourceExhausted,
        ] {
            assert!(matches!(mapped(code), RPCError::Unreachable(_)), "{code:?}");
        }
    }

    #[test]
    fn a_deadline_is_a_timeout_and_other_failures_are_network_errors() {
        assert!(matches!(
            mapped(Code::DeadlineExceeded),
            RPCError::Timeout(Timeout { timeout, .. }) if timeout == Duration::from_millis(50)
        ));
        for code in [Code::Internal, Code::InvalidArgument, Code::Unknown] {
            assert!(matches!(mapped(code), RPCError::Network(_)), "{code:?}");
        }
    }

    /// A pool whose peer `receiver-2` has an address that does not parse.
    fn unparsable() -> Peers {
        let addresses = [("receiver-2".to_owned(), "not an address\n".to_owned())];
        Peers::plaintext().with_addresses(addresses)
    }

    async fn vote_to(node: &str, peers: &Peers) -> Result<VoteResponse<RaftTypes>, RpcError> {
        let mut network = peers.network(NodeId::from(1), 0);
        let mut client = network.new_client(NodeId::from(2), &node.to_owned()).await;
        let rpc = VoteRequest::new(Vote::new(1, NodeId::from(1)), None);
        client
            .vote(rpc, RPCOption::new(Duration::from_secs(1)))
            .await
    }

    /// The node data is a `node_id` (§6.1), dialled at its configured
    /// address, never as an address itself.
    #[tokio::test]
    async fn a_peer_is_dialled_at_its_configured_address_not_its_node_data() {
        let addr = "127.0.0.1:4320".to_owned();
        let peers = Peers::plaintext().with_addresses([("receiver-2".to_owned(), addr.clone())]);
        let mut network = peers.network(NodeId::from(1), 0);
        let named = network
            .new_client(NodeId::from(2), &"receiver-2".to_owned())
            .await;
        assert!(named.channel.is_ok());
        assert_eq!(named.addr, addr, "spans name the address dialled");
        let by_address = network.new_client(NodeId::from(2), &addr).await;
        assert!(by_address.channel.is_err(), "an address is not a node_id");

        let result = vote_to("receiver-3", &peers).await;
        assert!(
            matches!(result, Err(RPCError::Unreachable(_))),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn an_unparsable_peer_address_is_unreachable() {
        let result = vote_to("receiver-2", &unparsable()).await;
        assert!(
            matches!(result, Err(RPCError::Unreachable(_))),
            "{result:?}"
        );
    }

    /// An append that splits into two pieces: three 7 MiB entries.
    fn split_append() -> AppendEntriesRequest<RaftTypes> {
        let entries = (0..3)
            .map(|index| {
                let batch = ourios_wal::TenantBatch::encode("acme", &vec![7; 7 * 1024 * 1024])
                    .expect("batch");
                let batch = TenantBatchBytes::new(batch).expect("valid");
                Entry {
                    log_id: WireLogId { term: 1, index }.into(),
                    payload: openraft::EntryPayload::Normal(batch.into()),
                }
            })
            .collect();
        AppendEntriesRequest {
            vote: Vote::new_committed(1, NodeId::from(1)),
            prev_log_id: None,
            entries,
            leader_commit: None,
        }
    }

    /// Once `openraft` drops the answers mid-append, the append's
    /// remaining pieces are neither encoded nor sent.
    #[tokio::test]
    async fn a_released_stream_sends_no_more_of_a_split_append() {
        let client = client();
        let call = StreamCall::client(Tracing::default(), STREAM_APPEND, Peer::parse(&client.addr));
        let sent = Arc::new(Sent {
            unanswered: Mutex::default(),
            refused: Mutex::default(),
            carried: call.carried(),
            link: client.link(),
        });
        let (release, released) = oneshot::channel();
        let input =
            futures_util::stream::iter([split_append()]).chain(futures_util::stream::pending());
        let mut requests = Box::pin(outbound(client.to, input, Arc::clone(&sent), released));

        let first = requests.next().await.expect("the first piece");
        assert_eq!(first.entries.len(), 2, "the append splits");
        drop(release);
        let rest = tokio::time::timeout(Duration::from_secs(5), requests.next())
            .await
            .expect("the request stream ends");
        assert!(
            rest.is_none(),
            "a piece went out after release: {:?} entries",
            rest.map(|piece| piece.entries.len())
        );
        assert_eq!(sent.unanswered().len(), 1, "only the first piece was sent");
    }

    #[tokio::test]
    async fn a_stream_to_an_unparsable_address_waits_for_the_first_append() {
        let mut network = unparsable().network(NodeId::from(1), 0);
        let mut client = network
            .new_client(NodeId::from(2), &"receiver-2".to_owned())
            .await;
        let option = || RPCOption::new(Duration::from_secs(1));
        let held = client.stream_append(futures_util::stream::pending(), option());
        let waited = tokio::time::timeout(Duration::from_millis(100), held).await;
        assert!(waited.is_err(), "refused before the first append");
        drop(waited);

        let rpc = AppendEntriesRequest {
            vote: Vote::new_committed(1, NodeId::from(1)),
            prev_log_id: None,
            entries: Vec::new(),
            leader_commit: None,
        };
        let opened = client
            .stream_append(futures_util::stream::iter([rpc]), option())
            .await;
        assert!(
            matches!(opened.as_ref().err(), Some(RPCError::Unreachable(_))),
            "{:?}",
            opened.err()
        );
    }
}
