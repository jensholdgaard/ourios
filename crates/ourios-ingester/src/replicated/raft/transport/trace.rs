//! Peer-RPC spans: gRPC client and server spans under the RPC
//! conventions (RFC 0038 §3.5, RFC 0065 §6.9).
//!
//! An append without entries is a heartbeat or a commit-only append, sent
//! every heartbeat interval per group and peer, so a span each would be
//! most of a node's trace volume. It gets a span only when it fails, built
//! once the failure is known: `tracing` cannot backdate a span, so that
//! one goes through the `OpenTelemetry` API with the call's real start.
//!
//! A `StreamAppend` stream gets one span on each side, built the same way
//! when it ends, and only when it carried entries or failed: what a
//! stream carries is not known when it opens, and a heartbeat is a stream
//! of one entry-less append.
//!
//! A unary call carries its client span's trace context in its metadata
//! ([`inject_current`]), and the server's span continues it, the client
//! span its parent (RFC 0065 §6.9). A stream's client span is built only
//! when the stream ends, so a stream carries none and its server span is
//! a root.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Instant, SystemTime};

use opentelemetry::global::BoxedSpan;
use opentelemetry::metrics::Histogram;
use opentelemetry::trace::{Span as _, SpanBuilder, SpanKind, Status, Tracer as _};
use opentelemetry::{Context, KeyValue};
use tonic::Code;

use super::wire;

/// `rpc.client.call.duration`, the stable RPC client metric: the calls
/// measured on it, by method, status and peer (RFC 0065 §6.9).
#[derive(Clone)]
pub(super) struct CallDuration(Histogram<f64>);

impl Default for CallDuration {
    fn default() -> Self {
        Self::on(&ourios_core::telemetry::meter("ourios.replication"))
    }
}

impl CallDuration {
    pub(super) fn on(meter: &opentelemetry::metrics::Meter) -> Self {
        Self(
            meter
                .f64_histogram("rpc.client.call.duration")
                .with_unit("s")
                .with_description("Measures the duration of an outgoing gRPC call.")
                .with_boundaries(ourios_core::histogram_buckets::GRPC_DURATION_S.to_vec())
                .build(),
        )
    }
}

/// Where a failed untraced call's span is recorded: the process-global
/// tracer provider, or a tracer of its own (tests).
#[derive(Clone, Default)]
pub(super) enum Tracing {
    #[default]
    Global,
    #[cfg(test)]
    Owned(std::sync::Arc<opentelemetry::global::BoxedTracer>),
}

impl Tracing {
    fn start(&self, builder: SpanBuilder, parent: &Context) -> BoxedSpan {
        match self {
            Self::Global => ourios_core::telemetry::tracer("ourios.replication")
                .build_with_context(builder, parent),
            #[cfg(test)]
            Self::Owned(tracer) => tracer.build_with_context(builder, parent),
        }
    }
}

/// Carry the current span's trace context in `request`'s metadata, for the
/// peer's server span to continue.
pub(super) fn inject_current<T>(request: &mut tonic::Request<T>) {
    use tracing_opentelemetry::OpenTelemetrySpanExt as _;

    let context = tracing::Span::current().context();
    ourios_serving::inject_context_into_metadata(&context, request.metadata_mut());
}

/// Whether a request is traced whether or not it fails.
pub(super) trait Traced {
    fn traced(&self) -> bool {
        true
    }
}

impl Traced for wire::AppendRequest {
    fn traced(&self) -> bool {
        !self.entries.is_empty()
    }
}

impl Traced for wire::WireVoteRequest {}
impl Traced for wire::SnapshotRequest {}

/// The host and port of a `host:port` peer address.
#[derive(Clone, Copy)]
pub(super) struct Peer<'a> {
    host: &'a str,
    port: Option<u16>,
}

impl<'a> Peer<'a> {
    pub(super) fn parse(addr: &'a str) -> Self {
        match addr.rsplit_once(':') {
            Some((host, port)) => Self {
                host,
                port: port.parse().ok(),
            },
            None => Self {
                host: addr,
                port: None,
            },
        }
    }
}

/// Which end of the call a span records, which decides the codes that
/// fail it: every non-`OK` code fails a client span, and only the codes
/// semconv lists fail a server span (the receiver's rule, `grpc.rs`).
#[derive(Clone, Copy)]
enum Side {
    Client,
    Server,
}

impl Side {
    fn fails(self, code: Code) -> bool {
        match self {
            Self::Client => code != Code::Ok,
            Self::Server => matches!(
                code,
                Code::Unknown
                    | Code::DeadlineExceeded
                    | Code::Unimplemented
                    | Code::Internal
                    | Code::Unavailable
                    | Code::DataLoss
            ),
        }
    }

    fn kind(self) -> SpanKind {
        match self {
            Self::Client => SpanKind::Client,
            Self::Server => SpanKind::Server,
        }
    }

    fn otel_kind(self) -> &'static str {
        match self {
            Self::Client => "client",
            Self::Server => "server",
        }
    }
}

/// The gRPC status name semconv's `rpc.status_code` carries.
fn code_name(code: Code) -> &'static str {
    match code {
        Code::Ok => "OK",
        Code::Cancelled => "CANCELLED",
        Code::Unknown => "UNKNOWN",
        Code::InvalidArgument => "INVALID_ARGUMENT",
        Code::DeadlineExceeded => "DEADLINE_EXCEEDED",
        Code::NotFound => "NOT_FOUND",
        Code::AlreadyExists => "ALREADY_EXISTS",
        Code::PermissionDenied => "PERMISSION_DENIED",
        Code::ResourceExhausted => "RESOURCE_EXHAUSTED",
        Code::FailedPrecondition => "FAILED_PRECONDITION",
        Code::Aborted => "ABORTED",
        Code::OutOfRange => "OUT_OF_RANGE",
        Code::Unimplemented => "UNIMPLEMENTED",
        Code::Internal => "INTERNAL",
        Code::Unavailable => "UNAVAILABLE",
        Code::DataLoss => "DATA_LOSS",
        Code::Unauthenticated => "UNAUTHENTICATED",
    }
}

/// The `rpc.method` of a request path: the path without its leading `/`.
pub(super) fn rpc_method(path: &'static str) -> &'static str {
    path.strip_prefix('/').unwrap_or(path)
}

/// One peer RPC's span, open from the start for a traced request and
/// built at the end for an untraced one that failed.
pub(super) struct Call<'a> {
    side: Side,
    method: &'static str,
    peer: Option<Peer<'a>>,
    started: SystemTime,
    /// The monotonic start its duration is measured from; `started` only
    /// stamps the span.
    clock: Instant,
    span: Option<tracing::Span>,
    tracing: Tracing,
    /// Where a measured call records its duration when it ends.
    duration: Option<CallDuration>,
    ended: bool,
    /// The trace it continues: the current one on the client side, the
    /// caller's on the server side.
    parent: Context,
}

impl<'a> Call<'a> {
    /// A call to `peer`.
    pub(super) fn client(
        tracing: Tracing,
        path: &'static str,
        peer: Peer<'a>,
        traced: bool,
    ) -> Self {
        Self::open(
            tracing,
            (Side::Client, Context::current()),
            path,
            Some(peer),
        )
        .traced(traced)
    }

    /// A call to `peer` that could not be sent: recorded as a failed
    /// client span, as one whose connection fails is.
    pub(super) fn unreached(
        (tracing, duration): (Tracing, &CallDuration),
        path: &'static str,
        peer: Option<Peer<'a>>,
    ) {
        Self::open(tracing, (Side::Client, Context::current()), path, peer)
            .traced(true)
            .measured(duration)
            .finish(Code::Unavailable);
    }

    /// The call, its duration recorded on `duration` when it ends.
    pub(super) fn measured(mut self, duration: &CallDuration) -> Self {
        self.duration = Some(duration.clone());
        self
    }

    /// A call from a peer whose trace context is `parent`.
    pub(super) fn server(
        tracing: Tracing,
        path: &'static str,
        traced: bool,
        parent: Context,
    ) -> Self {
        Self::open(tracing, (Side::Server, parent), path, None).traced(traced)
    }

    fn open(
        tracing: Tracing,
        (side, parent): (Side, Context),
        path: &'static str,
        peer: Option<Peer<'a>>,
    ) -> Self {
        Self {
            side,
            method: rpc_method(path),
            peer,
            started: SystemTime::now(),
            clock: Instant::now(),
            span: None,
            tracing,
            duration: None,
            ended: false,
            parent,
        }
    }

    fn traced(mut self, traced: bool) -> Self {
        if traced {
            // The span takes its parent from the current context as it opens
            // (RFC 0039 §3.3), so the caller's is current while it does.
            let _attached = self.parent.clone().attach();
            self.span = Some(self.tracing_span());
        }
        self
    }

    fn tracing_span(&self) -> tracing::Span {
        let host = self.peer.map(|p| p.host);
        let port = self.peer.and_then(|p| p.port).map(i64::from);
        tracing::info_span!(
            "peer rpc",
            otel.name = self.method,
            otel.kind = self.side.otel_kind(),
            rpc.system.name = "grpc",
            rpc.method = self.method,
            server.address = host,
            server.port = port,
            rpc.status_code = tracing::field::Empty,
            otel.status_code = tracing::field::Empty,
            error.type = tracing::field::Empty,
        )
    }

    /// The span to run the call under; a disabled one when untraced.
    pub(super) fn span(&self) -> tracing::Span {
        self.span.clone().unwrap_or_else(tracing::Span::none)
    }

    pub(super) fn finish(self, code: Code) {
        self.end(code, false);
    }

    /// End the call; an untraced one that `carried` entries is recorded
    /// whatever its code.
    fn end(mut self, code: Code, carried: bool) {
        self.close(code, carried);
    }

    fn close(&mut self, code: Code, carried: bool) {
        self.ended = true;
        let name = code_name(code);
        let failed = self.side.fails(code);
        match &self.span {
            Some(span) => {
                span.record("rpc.status_code", name);
                if failed {
                    ourios_core::telemetry::record_span_error(span, name);
                }
            }
            None if failed || carried => self.built_span(name, failed),
            None => {}
        }
        if let Some(CallDuration(histogram)) = &self.duration {
            let took = self.clock.elapsed().as_secs_f64();
            histogram.record(took, &self.attributes(name, failed));
        }
    }

    fn built_span(&self, name: &'static str, failed: bool) {
        let builder = SpanBuilder::from_name(self.method)
            .with_kind(self.side.kind())
            .with_start_time(self.started)
            .with_attributes(self.attributes(name, failed));
        let mut span = self.tracing.start(builder, &self.parent);
        if failed {
            span.set_status(Status::error(""));
        }
        span.end();
    }

    /// The RPC attributes of a call that ended on the status `name`.
    fn attributes(&self, name: &'static str, failed: bool) -> Vec<KeyValue> {
        let mut attributes = vec![
            KeyValue::new("rpc.system.name", "grpc"),
            KeyValue::new("rpc.method", self.method),
            KeyValue::new("rpc.status_code", name),
        ];
        if failed {
            attributes.push(KeyValue::new(ourios_core::telemetry::ERROR_TYPE, name));
        }
        if let Some(peer) = self.peer {
            attributes.push(KeyValue::new("server.address", peer.host.to_owned()));
            if let Some(port) = peer.port {
                attributes.push(KeyValue::new("server.port", i64::from(port)));
            }
        }
        attributes
    }
}

/// A measured call dropped before it ended was cancelled by its holder,
/// as when a query's client goes away: it is recorded as `CANCELLED`.
impl Drop for Call<'_> {
    fn drop(&mut self) {
        if !self.ended && self.duration.is_some() {
            self.close(Code::Cancelled, false);
        }
    }
}

/// Whether a stream carried any entries: noted by the task that moves
/// its requests, read when its span is recorded.
#[derive(Clone, Default)]
pub(super) struct Carried(Arc<AtomicBool>);

impl Carried {
    pub(super) fn note(&self, request: &impl Traced) {
        if request.traced() {
            self.0.store(true, Ordering::Relaxed);
        }
    }

    fn get(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

/// One `StreamAppend` stream's call, recorded when it drops with the
/// code it ended on: `CANCELLED` unless [`Self::end`] says otherwise, as
/// a stream dropped midway was cancelled by its holder.
pub(super) struct StreamCall<'a> {
    call: Option<Call<'a>>,
    code: Code,
    carried: Carried,
}

impl<'a> StreamCall<'a> {
    pub(super) fn client(tracing: Tracing, path: &'static str, peer: Peer<'a>) -> Self {
        Self::of(Call::client(tracing, path, peer, false))
    }

    pub(super) fn server(tracing: Tracing, path: &'static str) -> Self {
        Self::of(Call::server(tracing, path, false, Context::new()))
    }

    fn of(call: Call<'a>) -> Self {
        Self {
            call: Some(call),
            code: Code::Cancelled,
            carried: Carried::default(),
        }
    }

    pub(super) fn carried(&self) -> Carried {
        self.carried.clone()
    }

    pub(super) fn end(&mut self, code: Code) {
        self.code = code;
    }
}

impl Drop for StreamCall<'_> {
    fn drop(&mut self) {
        if let Some(call) = self.call.take() {
            call.end(self.code, self.carried.get());
        }
    }
}
