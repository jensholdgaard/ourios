//! The querier role (RFC 0016): an HTTP/JSON query API over the logs DSL
//! (RFC 0002), executed by the `ourios-querier` engine (RFC 0007).
//!
//! `POST /v1/query` accepts a DSL statement — `text/plain` (the text grammar)
//! or `application/json` (either a `{"query": "<dsl>"}` wrapper or RFC 0002's
//! structured-IR JSON) — with a required `X-Ourios-Tenant` header. A `Logs`
//! statement runs through [`Querier::run_query`], a `Drift` statement through
//! [`Querier::run_drift`] (RFC 0010). The reply is `200` JSON: the matching
//! rows (rendered [`LogRow`]s, RFC 0017) plus the pruning stats
//! (`row_groups_scanned` / `row_groups_pruned` / `bytes_read`) so a caller sees
//! the pillar-1 win directly.
//!
//! **H6.** Every error is Ourios-owned; no `DataFusion` type, SQL string, or
//! query plan ever appears in a response — DSL/compile failures map to `400`
//! with `{ "error": { "kind", "message" } }`, and an execution failure to
//! `500` whose message is the engine's already-scrubbed `Display` (RFC0007.3).
//!
//! `serve` / `QuerierHandle` mirror the receiver role's topology (RFC 0003):
//! bind a listener, serve it with `ourios_serving::serve::serve_http`,
//! and expose the bound address + a `shutdown()` future over a `watch` channel.

use crate::tail_source::NoReplicatedLayout;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use opentelemetry::KeyValue;
use opentelemetry::context::FutureExt as _;
use opentelemetry::metrics::{Counter, Histogram};
use ourios_serving::auth::{AuthBinding, AuthError, AuthResolver};
use ourios_serving::serve::{PlainListener, serve_http};
use ourios_serving::tls::{ALPN_HTTP, TlsSettings};
use ourios_serving::tls_serve::{LISTENER_QUERIER, TlsListener, reloading_acceptor};
use ourios_serving::{HttpClient, extract_context};
use serde::Serialize;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use ourios_core::histogram_buckets;
use ourios_core::otlp::canonical;
use ourios_core::tenant::TenantId;
use ourios_miner::reconstruct::Reconstruction;
use ourios_parquet::{PromotedAttributes, StoreConfig};
use ourios_querier::dsl::ir::Stage;
use ourios_querier::dsl::{self, Statement};
use ourios_querier::{
    AggregateGroup, DriftResult, LogBody, LogRow, Querier, QueryOptions, QueryResult, QueryStats,
};
use ourios_semconv as semconv;

/// The `X-Ourios-Tenant` request header (RFC 0016 §3.3) — kept out of the DSL
/// body so the grammar stays tenant-agnostic.
const TENANT_HEADER: &str = "x-ourios-tenant";

/// Default rows returned when a query carries no `limit` stage (RFC 0016 §7).
/// The endpoint returns rows by design, so an unbounded query is given this
/// cap rather than a count-only result (RFC 0017 populates `records` only when
/// the query has a limit).
pub(crate) const DEFAULT_LIMIT: u64 = 1000;
/// Hard cap on returned rows (RFC 0016 §7): a query's own `limit` is clamped to
/// this so a client can't request an unbounded materialisation.
pub(crate) const MAX_LIMIT: u64 = 10_000;
/// Max request-body size (a DSL statement is small; cap it so an oversized body
/// can't exhaust memory via the `Bytes` extractor — mirrors the receiver's
/// `DefaultBodyLimit`).
pub const MAX_BODY_BYTES: usize = 1024 * 1024;

/// Querier role configuration (RFC 0016 §3.2).
#[derive(Debug, Clone)]
pub struct QuerierConfig {
    /// The HTTP listen address (`OURIOS_QUERIER_HTTP_ADDR`).
    pub http_addr: SocketAddr,
    /// RFC 0030 §3.1 — TLS on the querier listener (`querier.http_tls`),
    /// covering the whole HTTP surface (`/v1/query` and `/mcp`); `None`
    /// serves plaintext.
    pub http_tls: Option<TlsSettings>,
    /// The data + audit store to query (RFC 0019): a local-filesystem root
    /// (`OURIOS_BUCKET_ROOT`) or an S3-compatible bucket (`OURIOS_S3_*`),
    /// resolved by the server (`main.rs`).
    pub store: StoreConfig,
    /// Serve the RFC 0027 MCP surface at `/mcp` (`querier.mcp.enabled`;
    /// default off). The RFC 0026 gate applies to it identically.
    pub mcp_enabled: bool,
    /// The effective RFC 0022 promoted attribute set
    /// (`storage.promoted_attributes`) — the same set the write paths
    /// apply; the MCP query-schema resource publishes it (RFC 0032 §3.1).
    pub promoted: PromotedAttributes,
    /// The RFC 0026/0029 credential resolver (`is_open()` = open mode,
    /// §3.1). Otherwise every request must carry a resolvable
    /// `Authorization: Bearer` credential (→ 401) and its
    /// `x-ourios-tenant` must fall inside the resolved binding's set
    /// (→ 403); the missing-tenant 400 is unchanged (§3.3).
    pub auth: AuthResolver,
    /// The look-back applied to a query with no `range(...)` stage — the
    /// server-supplied default window the DSL compiler expects (RFC 0002 §4 P5;
    /// RFC 0016 §7).
    pub default_window_nanos: u64,
    /// The idle time between background template-map refresh passes
    /// (RFC 0060); `None` runs no refresh task.
    pub template_map_refresh: Option<Duration>,
    /// The replicated WAL's tail pool and the querier's client
    /// certificate (`querier.tail`, RFC 0065 §3.8); `None` reads no tail.
    pub tail: Option<crate::config::wal::QuerierTail>,
}

/// The query engine `config` describes: its store, promoted attributes and,
/// with `querier.tail`, the replicated WAL's tail. Without it, a store
/// holding a replicated WAL refuses the start, and every query checks again
/// that none has appeared (RFC 0065 §3.8).
async fn querier_from(config: &QuerierConfig) -> Result<Querier, String> {
    // Pre-create the local store root (the read paths already treat a missing
    // dir as empty, so this is not about query correctness): it surfaces a
    // permission/creation problem at startup rather than later, and matches the
    // receiver role's bootstrap. An S3 backend needs no such step.
    if let StoreConfig::Local(root) = &config.store {
        std::fs::create_dir_all(root)
            .map_err(|e| format!("create store root {}: {e}", root.display()))?;
    }
    let querier = Querier::from_store_config(&config.store)
        .map_err(|e| format!("build querier store: {e}"))?
        .with_promoted_attributes(config.promoted.clone());
    if let Some(tail) = &config.tail {
        return Ok(querier.with_tail(Arc::new(replicated_tail(&config.store, tail)?)));
    }
    let check = NoReplicatedLayout::new(querier_store(&config.store, "querier")?);
    check.at_start().await?;
    Ok(querier.with_no_tail_check(Arc::new(check)))
}

fn querier_store(store: &StoreConfig, section: &str) -> Result<ourios_parquet::Store, String> {
    Ok(store
        .open()
        .map_err(|e| format!("{section}: open store: {e}"))?
        .with_caller(ourios_parquet::Caller::Querier))
}

/// The tail reader `tail` configures, over `store`'s replicated layout.
fn replicated_tail(
    store: &StoreConfig,
    tail: &crate::config::wal::QuerierTail,
) -> Result<crate::tail_source::ReplicatedTail, String> {
    crate::tail_source::ReplicatedTail::new(querier_store(store, "querier.tail")?, tail)
}

/// A running querier role: the resolved bound address plus the handle to shut
/// it down (mirrors `ReceiverHandle`).
pub struct QuerierHandle {
    pub http_addr: SocketAddr,
    shutdown: watch::Sender<()>,
    http: JoinHandle<()>,
    refresh: Option<JoinHandle<()>>,
}

impl QuerierHandle {
    /// Signal the listener and the refresh task to stop and await both. A
    /// send error just means they already stopped. The refresh task exits
    /// at once: it abandons an acquisition in flight rather than waiting
    /// for it (RFC 0060 §3.1).
    ///
    /// # Errors
    ///
    /// A task's join error, as a `String` (no engine type crosses the
    /// boundary).
    pub async fn shutdown(self) -> Result<(), String> {
        let _ = self.shutdown.send(());
        let http = self
            .http
            .await
            .map_err(|e| format!("HTTP listener task: {e}"));
        let refresh = match self.refresh {
            Some(task) => task
                .await
                .map_err(|e| format!("template-map refresh task: {e}")),
            None => Ok(()),
        };
        http.and(refresh)
    }
}

/// `ourios.query.kind` attribute values (RFC 0016 §3.6).
pub(crate) const QUERY_KIND_LOGS: &str = "logs";
pub(crate) const QUERY_KIND_DRIFT: &str = "drift";
/// The `ourios.query.kind` value for a request rejected before kind
/// dispatch (RFC 0026 §3.4) — authn/authz, the tenant header and the body
/// parse all answer before the statement is known, so neither `logs` nor
/// `drift` applies.
const QUERY_KIND_REJECTED: &str = "rejected";
/// `ourios.query.row_group.state` attribute values.
const ROW_GROUP_SCANNED: &str = "scanned";
const ROW_GROUP_PRUNED: &str = "pruned";
/// `ourios.query.completeness` attribute values (RFC 0065 §6.9).
const ANSWER_COMPLETE: &str = "complete";
const ANSWER_PARTIAL: &str = "partial";
/// The upstream OpenTelemetry `error.type` attribute key — a failed query is
/// recorded on the duration metric with this set, not as a bespoke error metric
/// (the "recording errors on metrics" convention).
const ERROR_TYPE: &str = "error.type";

/// The querier role's OpenTelemetry instruments (RFC 0016 §3.6): a query-duration
/// histogram (by kind, and `error.type` on failure) and the scanned-vs-pruned
/// row-group counter. Built against the global meter, so they resolve to
/// whatever `MeterProvider` the process installed (RFC 0001 §6.8).
pub(crate) struct QuerierMetrics {
    duration: Histogram<f64>,
    row_groups: Counter<u64>,
    /// `ourios.query.files`: Parquet files one query opened.
    files: Histogram<u64>,
    /// `ourios.query.read.size`: bytes one query fetched from storage.
    read_size: Histogram<u64>,
    /// `ourios.query.visibility` (RFC 0047 §3.4): queries by two-step branch.
    visibility: Counter<u64>,
    /// `ourios.reader.cell.undecodable` (RFC 0069 §3.2): stored cells a
    /// query returned degraded.
    undecodable: Counter<u64>,
}

impl QuerierMetrics {
    fn new() -> Self {
        Self::from_meter(&ourios_core::telemetry::meter("ourios.query"))
    }

    pub(crate) fn from_meter(meter: &opentelemetry::metrics::Meter) -> Self {
        let duration = meter
            .f64_histogram(semconv::OURIOS_QUERY_DURATION)
            .with_description(semconv::OURIOS_QUERY_DURATION_DESCRIPTION)
            .with_unit(semconv::OURIOS_QUERY_DURATION_UNIT)
            .with_boundaries(histogram_buckets::LONG_DURATION_S.to_vec())
            .build();
        let row_groups = meter
            .u64_counter(semconv::OURIOS_QUERY_ROW_GROUPS)
            .with_description(semconv::OURIOS_QUERY_ROW_GROUPS_DESCRIPTION)
            .with_unit(semconv::OURIOS_QUERY_ROW_GROUPS_UNIT)
            .build();
        let files = meter
            .u64_histogram(semconv::OURIOS_QUERY_FILES)
            .with_description(semconv::OURIOS_QUERY_FILES_DESCRIPTION)
            .with_unit(semconv::OURIOS_QUERY_FILES_UNIT)
            .with_boundaries(histogram_buckets::FILE_COUNT.to_vec())
            .build();
        let read_size = meter
            .u64_histogram(semconv::OURIOS_QUERY_READ_SIZE)
            .with_description(semconv::OURIOS_QUERY_READ_SIZE_DESCRIPTION)
            .with_unit(semconv::OURIOS_QUERY_READ_SIZE_UNIT)
            .with_boundaries(histogram_buckets::SIZE_BYTES.to_vec())
            .build();
        // Seed each pruning state with a zero so both series are visible before
        // the first query. The `state` attribute is required (there is no
        // attribute-free series), so this seeds once per value rather than the
        // ingester's single attribute-free `add(0, &[])`.
        row_groups.add(0, &Self::state_attrs(ROW_GROUP_SCANNED));
        row_groups.add(0, &Self::state_attrs(ROW_GROUP_PRUNED));
        let visibility = meter
            .u64_counter(semconv::OURIOS_QUERY_VISIBILITY)
            .with_description(semconv::OURIOS_QUERY_VISIBILITY_DESCRIPTION)
            .with_unit(semconv::OURIOS_QUERY_VISIBILITY_UNIT)
            .build();
        for branch in [
            crate::visibility::BRANCH_TENANT_WIDE,
            crate::visibility::BRANCH_METADATA_MASKED,
            crate::visibility::BRANCH_SCOPED,
        ] {
            visibility.add(0, &Self::branch_attrs(branch));
        }
        let undecodable = meter
            .u64_counter(semconv::OURIOS_READER_CELL_UNDECODABLE)
            .with_description(semconv::OURIOS_READER_CELL_UNDECODABLE_DESCRIPTION)
            .with_unit(semconv::OURIOS_READER_CELL_UNDECODABLE_UNIT)
            .build();
        Self {
            duration,
            row_groups,
            files,
            read_size,
            visibility,
            undecodable,
        }
    }

    fn branch_attrs(branch: &'static str) -> [KeyValue; 1] {
        [KeyValue::new(
            semconv::OURIOS_QUERY_VISIBILITY_BRANCH,
            branch,
        )]
    }

    /// Record which RFC 0047 §3.4 branch a query took.
    pub(crate) fn record_visibility(&self, branch: &'static str) {
        self.visibility.add(1, &Self::branch_attrs(branch));
    }

    fn state_attrs(state: &'static str) -> [KeyValue; 1] {
        [KeyValue::new(semconv::OURIOS_QUERY_ROW_GROUP_STATE, state)]
    }

    /// Record a successful query: its wall-clock duration (by kind), the
    /// scanned/pruned row-group split (the two states partition the candidates,
    /// so the B1 pruned fraction is derivable in the backend), the files it
    /// opened, and `bytes_read`, every byte it fetched from storage.
    fn record_ok(
        &self,
        (kind, complete): (&'static str, bool),
        elapsed: Duration,
        stats: &QueryStats,
        bytes_read: u64,
    ) {
        self.duration
            .record(elapsed.as_secs_f64(), &Self::answered(kind, complete));
        let kind = [KeyValue::new(semconv::OURIOS_QUERY_KIND, kind)];
        self.files.record(stats.files_opened, &kind);
        self.read_size.record(bytes_read, &kind);
        self.row_groups.add(
            stats.row_groups_scanned,
            &Self::state_attrs(ROW_GROUP_SCANNED),
        );
        self.row_groups.add(
            stats.row_groups_pruned,
            &Self::state_attrs(ROW_GROUP_PRUNED),
        );
    }

    /// Record a successful logs query. Its bytes include a template-map
    /// acquisition only when this query ran it, so a fold shared by
    /// concurrent queries counts once across them.
    pub(crate) fn record_logs(&self, tenant: &TenantId, elapsed: Duration, result: &QueryResult) {
        let bytes = result.total_bytes_read();
        let answer = (QUERY_KIND_LOGS, result.is_complete());
        self.record_ok(answer, elapsed, &result.stats, bytes);
        for (column, cells) in result.stats.undecodable_cells.by_column() {
            if cells > 0 {
                self.undecodable.add(
                    cells,
                    &[
                        KeyValue::new(semconv::OURIOS_TENANT, tenant.as_str().to_owned()),
                        KeyValue::new(semconv::OURIOS_READER_COLUMN_NAME, column),
                    ],
                );
            }
        }
    }

    /// Record a successful drift query.
    pub(crate) fn record_drift(&self, elapsed: Duration, result: &DriftResult) {
        let bytes = result.bytes_fetched;
        self.record_ok((QUERY_KIND_DRIFT, true), elapsed, &result.stats, bytes);
    }

    /// Record a failed query: its duration, tagged with `error.type`.
    /// Record a stats-less operation's duration (the RFC 0027 registry
    /// fold has no scan, so no row-group split to add).
    pub(crate) fn record_duration(&self, kind: &'static str, elapsed: Duration) {
        self.duration
            .record(elapsed.as_secs_f64(), &Self::answered(kind, true));
    }

    /// The duration attributes of an answered query of `kind`: whether it
    /// read everything it should have, or named what it could not (RFC
    /// 0065 §6.9, B17).
    fn answered(kind: &'static str, complete: bool) -> [KeyValue; 2] {
        let completeness = if complete {
            ANSWER_COMPLETE
        } else {
            ANSWER_PARTIAL
        };
        [
            KeyValue::new(semconv::OURIOS_QUERY_KIND, kind),
            KeyValue::new(semconv::OURIOS_QUERY_COMPLETENESS, completeness),
        ]
    }

    pub(crate) fn record_err(
        &self,
        kind: &'static str,
        elapsed: Duration,
        error_type: &'static str,
    ) {
        self.duration.record(
            elapsed.as_secs_f64(),
            &[
                KeyValue::new(semconv::OURIOS_QUERY_KIND, kind),
                KeyValue::new(ERROR_TYPE, error_type),
            ],
        );
    }
}

/// Shared handler state: the engine, the default window, and the metrics.
#[derive(Clone)]
struct QuerierState {
    querier: Arc<Querier>,
    default_window_nanos: u64,
    metrics: Arc<QuerierMetrics>,
    auth: AuthResolver,
}

/// Build the querier role's axum router over a **local** store root (RFC 0016
/// §3.3). Split out from [`serve`] so it can be driven in-process by tests; the
/// local backend is the test/dev default and the RFC 0019 regression guard.
pub fn router(bucket_root: PathBuf, default_window_nanos: u64) -> Router {
    router_with_auth(
        bucket_root,
        default_window_nanos,
        AuthResolver::static_only(None),
    )
}

/// [`router_with_auth`] plus the RFC 0027 `/mcp` surface — the fully
/// optioned constructor tests drive (RFC0027.1/.2). The query-schema
/// resource serves the default promoted set (`service.name` only).
pub fn router_with_mcp(
    bucket_root: PathBuf,
    default_window_nanos: u64,
    auth: AuthResolver,
    mcp_enabled: bool,
) -> Router {
    router_with_mcp_promoted(
        bucket_root,
        default_window_nanos,
        auth,
        mcp_enabled,
        &PromotedAttributes::default(),
    )
}

/// [`router_with_mcp`] with an explicit RFC 0022 promoted set — the
/// constructor the RFC 0032 query-schema tests drive (the resource's
/// `promoted_attributes` section is built from this set).
pub fn router_with_mcp_promoted(
    bucket_root: PathBuf,
    default_window_nanos: u64,
    auth: AuthResolver,
    mcp_enabled: bool,
    promoted: &PromotedAttributes,
) -> Router {
    router_from_querier(
        Querier::new(bucket_root).with_promoted_attributes(promoted.clone()),
        default_window_nanos,
        auth,
        mcp_enabled,
        promoted,
    )
}

/// [`router`] with an RFC 0026/0029 credential resolver — the authenticated
/// variant (`AuthResolver::is_open()` = open mode)
/// (`None` = open mode, identical to [`router`]).
pub fn router_with_auth(
    bucket_root: PathBuf,
    default_window_nanos: u64,
    auth: AuthResolver,
) -> Router {
    router_from_querier(
        Querier::new(bucket_root),
        default_window_nanos,
        auth,
        false,
        &PromotedAttributes::default(),
    )
}

/// Build the router from an already-constructed [`Querier`] — the shared core
/// of [`router`] (local) and [`serve`] (which builds the querier from the
/// resolved [`StoreConfig`], so the S3 backend is wired the same way).
pub(crate) fn router_from_querier(
    querier: Querier,
    default_window_nanos: u64,
    auth: AuthResolver,
    mcp_enabled: bool,
    promoted: &PromotedAttributes,
) -> Router {
    let state = QuerierState {
        querier: Arc::new(querier),
        default_window_nanos,
        metrics: Arc::new(QuerierMetrics::new()),
        auth: auth.clone(),
    };
    let mcp_querier = state.querier.clone();
    let mcp_metrics = state.metrics.clone();
    let router = Router::new()
        .route("/v1/query", post(handle_query))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(state);
    if mcp_enabled {
        // RFC 0027 §3.1: the MCP surface rides the same listener at
        // `/mcp`, behind the same RFC 0026 gate, over the same engine.
        router.nest(
            "/mcp",
            crate::mcp::mcp_router(
                mcp_querier,
                default_window_nanos,
                auth,
                mcp_metrics,
                promoted,
            ),
        )
    } else {
        router
    }
}

/// Serve the querier role per `config` (RFC 0016 §3.2). Binds the listener
/// (so a `:0` request resolves to a real port in the returned handle), then
/// serves with graceful shutdown over a `watch` channel.
///
/// # Errors
///
/// A `String` describing a store-root creation, bind, or `local_addr` failure.
pub async fn serve(config: QuerierConfig) -> Result<QuerierHandle, String> {
    let querier = querier_from(&config).await?;

    let listener = TcpListener::bind(config.http_addr)
        .await
        .map_err(|e| format!("bind HTTP {}: {e}", config.http_addr))?;
    let http_addr = listener
        .local_addr()
        .map_err(|e| format!("HTTP local_addr: {e}"))?;

    // RFC 0030 §3.2 — TLS on the querier listener when configured; the
    // reloading acceptor re-reads the cert on `reload_interval_secs`.
    let acceptor = match &config.http_tls {
        Some(tls) => Some(
            reloading_acceptor(tls, ALPN_HTTP, LISTENER_QUERIER)
                .map_err(|e| format!("querier.http_tls: {e}"))?,
        ),
        None => None,
    };

    let (shutdown, mut shutdown_rx) = watch::channel(());
    let refresh = config.template_map_refresh.map(|interval| {
        let refresher = querier.template_map_refresher();
        let mut shutdown_rx = shutdown_rx.clone();
        tokio::spawn(refresher.run(interval, async move {
            let _ = shutdown_rx.changed().await;
        }))
    });
    let app = router_from_querier(
        querier,
        config.default_window_nanos,
        config.auth,
        config.mcp_enabled,
        &config.promoted,
    );
    let http = tokio::spawn(async move {
        let shutdown = async move {
            let _ = shutdown_rx.changed().await;
        };
        match acceptor {
            Some(acceptor) => {
                serve_http(
                    TlsListener::new(listener, acceptor, LISTENER_QUERIER),
                    app,
                    shutdown,
                )
                .await;
            }
            None => {
                serve_http(
                    PlainListener::new(listener, LISTENER_QUERIER),
                    app,
                    shutdown,
                )
                .await;
            }
        }
    });

    Ok(QuerierHandle {
        http_addr,
        shutdown,
        http,
        refresh,
    })
}

/// `POST /v1/query` handler (RFC 0016 §3.3–§3.5).
///
/// RFC 0039: the caller's trace context is extracted here, in the
/// **un-instrumented** wrapper, and the span-producing future runs under it, so
/// the server span below is parented to the caller instead of rooting a new
/// trace. It cannot be done inside the instrumented fn: `set_parent` on an
/// already-entered span fails with `AlreadyStarted` (§3.3).
async fn handle_query(
    State(state): State<QuerierState>,
    client: HttpClient,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let parent = extract_context(&headers);
    handle_query_traced(state, &client, headers, body)
        .with_context(parent)
        .await
}

// RFC 0038: one request-scoped server span per query (low frequency, an ideal
// span root). `skip_all` keeps the headers/body off the span.
#[tracing::instrument(
    skip_all,
    name = "POST /v1/query",
    fields(
        otel.kind = "server",
        http.request.method = "POST",
        http.route = "/v1/query",
        client.address = client.address().map(tracing::field::display),
        client.port = client.port(),
        network.peer.address = client.address().map(tracing::field::display),
        network.peer.port = client.port(),
        user_agent.original = client.user_agent(),
        ourios.tenant = tracing::field::Empty,
        http.response.status_code = tracing::field::Empty,
        ourios.query.visibility.branch = tracing::field::Empty,
        otel.status_code = tracing::field::Empty,
        error.type = tracing::field::Empty,
    )
)]
async fn handle_query_traced(
    state: QuerierState,
    client: &HttpClient,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    // Record the outgoing status across every early-return path at the one
    // exit; the RFC 0016 flow lives in the inner fn, which runs inside this
    // span so its `ourios.tenant` record lands on it.
    let response = handle_query_inner(state, headers, body).await;
    ourios_core::telemetry::record_http_server_status(
        &tracing::Span::current(),
        response.status().as_u16(),
    );
    response
}

async fn handle_query_inner(state: QuerierState, headers: HeaderMap, body: Bytes) -> Response {
    // RFC 0026 §3.3: authentication precedes everything, including the
    // tenant check — 401 before 400 before 403, so an unauthenticated
    // probe learns nothing about the tenant contract. One undifferentiated
    // message (missing vs malformed vs unknown would be an oracle).
    let gate_started = Instant::now();
    let binding = match authenticate_query(&state, &headers, gate_started).await {
        Ok(binding) => binding,
        Err(rejection) => return *rejection,
    };

    // Tenant is required and checked here, before the engine is invoked
    // (RFC 0016 §3.3): a missing/empty header is a `400` that never scans data.
    let tenant = match tenant_from_headers(&headers) {
        Ok(tenant) => tenant,
        Err(e) => {
            let (kind, message) = e.rejection();
            return reject_bad_request(&state, gate_started, kind, &message);
        }
    };
    tracing::Span::current().record("ourios.tenant", tenant.as_str());

    // RFC 0026 §3.3: a well-formed tenant outside the authenticated token's
    // set is 403 — enforcement composes with (never replaces) the
    // structural per-tenant scan scoping below it.
    if let Some(binding) = &binding
        && !binding.may_read(tenant.as_str())
    {
        state.metrics.record_err(
            QUERY_KIND_REJECTED,
            gate_started.elapsed(),
            "permission_denied",
        );
        return error_response(
            StatusCode::FORBIDDEN,
            "tenant_denied",
            "the tenant is outside the authenticated token's allowed set",
        );
    }

    let (body, require_complete) = match completeness(&headers, &body) {
        Ok(lifted) => lifted,
        Err(message) => {
            return reject_bad_request(&state, gate_started, "invalid_query", &message);
        }
    };
    let statement = match parse_body(&headers, &body) {
        Ok(statement) => statement,
        Err(message) => {
            return reject_bad_request(&state, gate_started, "invalid_query", &message);
        }
    };

    // RFC 0047 §3.4: the two-step decides which rows this principal may see
    // inside the tenant — after the syntactic gates (a malformed query never
    // costs an enumeration), before the engine.
    let visibility = match crate::visibility::resolve(
        &state.auth,
        binding.as_ref(),
        tenant.as_str(),
        &state.metrics,
    )
    .await
    {
        Ok(visibility) => visibility,
        Err(rejection) => return reject_visibility(&state, gate_started, &rejection),
    };

    let now = now_unix_nano();
    let started = Instant::now();
    match statement {
        Statement::Logs(query) => {
            let options = query_options(visibility, require_complete);
            run_logs_query(&state, query, &tenant, now, options, started).await
        }
        Statement::Drift(query) => {
            if let Some(rejection) = crate::visibility::require_tenant_wide(visibility.as_ref()) {
                return reject_visibility(&state, gate_started, &rejection);
            }
            run_drift_query(&state, &query, &tenant, now, started).await
        }
    }
}

/// The drift arm of the query endpoint: run, record, encode.
async fn run_drift_query(
    state: &QuerierState,
    query: &ourios_querier::dsl::DriftQuery,
    tenant: &TenantId,
    now: u64,
    started: Instant,
) -> Response {
    let result = state.querier.run_drift(query, tenant, now).await;
    let elapsed = started.elapsed();
    match result {
        Ok(result) => served(
            state,
            QUERY_KIND_DRIFT,
            elapsed,
            &DriftResponse::from(&result),
            || state.metrics.record_drift(elapsed, &result),
        ),
        Err(e) => {
            state
                .metrics
                .record_err(QUERY_KIND_DRIFT, elapsed, query_error_type(&e));
            query_error_response(&e)
        }
    }
}

/// The stable `error.type` token for a [`QueryError`] (RFC 0016 §3.6) — a low
/// cardinality class, never the engine's detail (H6).
pub(crate) fn query_error_type(error: &ourios_querier::QueryError) -> &'static str {
    use ourios_querier::QueryError;
    match error {
        QueryError::TenantRequired => "tenant_required",
        QueryError::InvalidQuery { .. } => "invalid_query",
        QueryError::Storage { .. } | QueryError::StoreUnavailable { .. } => "storage",
        QueryError::Forbidden { .. } => "permission_denied",
        // RFC 0065 B17: part of the input unread, completeness required.
        QueryError::Incomplete { .. } => "incomplete",
        // OpenTelemetry's fallback for an unclassified error class.
        _ => "_OTHER",
    }
}

/// Read + validate the `X-Ourios-Tenant` header: `Missing` when absent
/// (or opaque bytes), else the RFC 0048 §3.1 grammar's verdict — the two
/// refusals carry distinct kinds at the call site.
fn tenant_from_headers(headers: &HeaderMap) -> Result<TenantId, TenantHeaderError> {
    let Some(value) = headers.get(TENANT_HEADER) else {
        return Err(TenantHeaderError::Missing);
    };
    // Present but not visible-ASCII text (obs-text bytes): off-grammar,
    // never conflated with an absent header.
    let Ok(value) = value.to_str() else {
        return Err(TenantHeaderError::NotText);
    };
    match TenantId::try_new(value.trim_matches(|c: char| c.is_ascii_whitespace())) {
        Ok(tenant) => Ok(tenant),
        // Present-but-empty keeps the RFC 0026 `missing_tenant` contract —
        // an empty header is as good as an absent one.
        Err(ourios_core::tenant::TenantIdError::Empty) => Err(TenantHeaderError::Missing),
        Err(e) => Err(TenantHeaderError::Invalid(e)),
    }
}

enum TenantHeaderError {
    Missing,
    NotText,
    Invalid(ourios_core::tenant::TenantIdError),
}

impl TenantHeaderError {
    /// The `400`'s error kind and message.
    fn rejection(&self) -> (&'static str, String) {
        match self {
            Self::Missing => (
                "missing_tenant",
                "the X-Ourios-Tenant header is required and must be non-empty".to_owned(),
            ),
            Self::NotText => (
                "invalid_tenant",
                "the X-Ourios-Tenant value must be visible ASCII text (RFC 0048 §3.1)".to_owned(),
            ),
            Self::Invalid(e) => (
                "invalid_tenant",
                format!("the X-Ourios-Tenant value is invalid: {e} (RFC 0048 §3.1)"),
            ),
        }
    }
}

/// Parse the body into a [`Statement`] by `Content-Type` (RFC 0016 §3.3):
/// `text/plain` → the text grammar; `application/json` → a `{"query": "<dsl>"}`
/// wrapper (unwrapped, then the text grammar) or the structured-IR JSON.
/// Returns the DSL error's message on failure.
fn parse_body(headers: &HeaderMap, body: &[u8]) -> Result<Statement, String> {
    let text =
        || std::str::from_utf8(body).map_err(|_| "request body is not valid UTF-8".to_owned());

    if is_json(headers) {
        let json = text()?;
        // Distinguish the `{"query": "<dsl text>"}` wrapper from the
        // structured-IR JSON by whether the body is that wrapper object.
        if let Ok(QueryWrapper { query }) = serde_json::from_str::<QueryWrapper>(json) {
            dsl::parse_statement(&query).map_err(|e| e.to_string())
        } else {
            dsl::parse_structured_statement(json).map_err(|e| e.to_string())
        }
    } else {
        // `text/plain` (and the unset / any-other default): the raw statement.
        dsl::parse_statement(text()?).map_err(|e| e.to_string())
    }
}

/// Whether the body is `application/json`, by its `Content-Type` alone.
fn is_json(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("application/json"))
}

/// RFC 0065 B17: `require_complete`, a JSON boolean on a JSON object body,
/// lifted out of it, so the wrapper and the structured-IR parsers see the
/// body they always have. Absent, or a body of another kind, is `false`.
fn completeness<'b>(
    headers: &HeaderMap,
    body: &'b [u8],
) -> Result<(std::borrow::Cow<'b, [u8]>, bool), String> {
    let unchanged = Ok((std::borrow::Cow::Borrowed(body), false));
    if !is_json(headers) {
        return unchanged;
    }
    let Ok(text) = std::str::from_utf8(body) else {
        return unchanged;
    };
    let Ok(serde_json::Value::Object(mut fields)) = serde_json::from_str(text) else {
        return unchanged;
    };
    match fields.remove("require_complete") {
        None => unchanged,
        Some(serde_json::Value::Bool(required)) => serde_json::to_vec(&fields)
            .map(|rest| (std::borrow::Cow::Owned(rest), required))
            .map_err(|e| format!("re-encode the query body: {e}")),
        Some(_) => Err("require_complete must be a JSON boolean".to_owned()),
    }
}

/// The engine options for a logs query: the RFC 0047 visibility decision,
/// and RFC 0065 B17's completeness requirement.
pub(crate) fn query_options(
    visibility: Option<ourios_querier::Visibility>,
    require_complete: bool,
) -> QueryOptions {
    let options = visibility.map_or_else(QueryOptions::default, |v| {
        QueryOptions::default().with_visibility(v)
    });
    if require_complete {
        options.with_require_complete()
    } else {
        options
    }
}

/// Ensure the query's stages carry a `limit` no larger than `cap` (RFC 0016
/// §7): a query's own limit is clamped to `cap`; a query with none gets
/// `default`. Normalizes to **exactly one** `Limit` stage so the engine returns
/// rows.
pub(crate) fn apply_limit(stages: &mut Vec<Stage>, default: u64, cap: u64) {
    // The compiler reads the *last* `Limit`. Normalize to exactly one — the
    // clamped last — keeping its position relative to the non-limit stages
    // (stage order is DSL pipeline semantics, RFC 0002) and dropping any
    // earlier shadowed limits. A query with no limit gets `default`, itself
    // clamped to `cap` so the "no larger than cap" contract holds even if a
    // caller misconfigures `default > cap`.
    let Some(last) = stages.iter().rposition(|s| matches!(s, Stage::Limit(_))) else {
        stages.push(Stage::Limit(default.min(cap)));
        return;
    };
    // Borrow the stage and copy out the `u64` (matching by value would be a
    // partial copy, not a move — `u64` is `Copy` — but the borrow is clearer).
    let clamped = match &stages[last] {
        Stage::Limit(value) => (*value).min(cap),
        _ => unreachable!("rposition matched a Limit stage"),
    };
    let mut idx = 0;
    stages.retain(|s| {
        let keep = !matches!(s, Stage::Limit(_)) || idx == last;
        idx += 1;
        keep
    });
    if let Some(Stage::Limit(n)) = stages.iter_mut().find(|s| matches!(s, Stage::Limit(_))) {
        *n = clamped;
    }
}

fn now_unix_nano() -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    u64::try_from(nanos).unwrap_or(u64::MAX)
}

// ---- response shapes (RFC 0016 §3.4) — all Ourios-owned, no engine type ----

#[derive(Serialize)]
struct StatsDto {
    row_groups_scanned: u64,
    row_groups_pruned: u64,
    bytes_read: u64,
    /// Rows an aggregation excluded for a NULL group key (RFC0002.15 —
    /// short/NULL `param(n)` slots, or an absent `OPTIONAL` field group
    /// term); `0` for non-aggregation queries.
    rows_excluded: u64,
}

impl From<&QueryStats> for StatsDto {
    fn from(s: &QueryStats) -> Self {
        Self {
            row_groups_scanned: s.row_groups_scanned,
            row_groups_pruned: s.row_groups_pruned,
            bytes_read: s.bytes_read,
            rows_excluded: s.rows_excluded,
        }
    }
}

#[derive(Serialize)]
pub(crate) struct LogQueryResponse {
    /// Total matching rows (the count) — unbounded by the `limit` (RFC 0017).
    rows: u64,
    stats: StatsDto,
    /// The returned rows, ≤ the effective limit.
    records: Vec<LogRowDto>,
    /// The executed aggregation's grouped-count map (RFC 0002 amendment
    /// 2026-07-15) — present iff the query carried a `count [by …]` stage.
    #[serde(skip_serializing_if = "Option::is_none")]
    aggregate: Option<Vec<AggregateGroupDto>>,
    /// RFC 0065 B17: the groups whose tail could not be read; omitted when
    /// every tail was read.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tail_unavailable: Vec<TailGroupDto>,
    /// RFC 0065 B17: the object keys and partition prefixes the store could
    /// not serve during an outage; omitted when it answered.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    parquet_unavailable: Vec<ObjectKeyDto>,
}

/// One entry of RFC 0065's `tail_unavailable`.
#[derive(Serialize)]
pub(crate) struct TailGroupDto {
    group: u32,
}

/// One entry of RFC 0065's `parquet_unavailable`.
#[derive(Serialize)]
pub(crate) struct ObjectKeyDto {
    key: String,
}

/// RFC 0065 B17's failure body: RFC 0016's error, `kind` `incomplete`, with
/// what was unread beside it, each list omitted when empty.
#[derive(Serialize)]
pub(crate) struct IncompleteDto {
    error: ErrorDetail,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tail_unavailable: Vec<TailGroupDto>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    parquet_unavailable: Vec<ObjectKeyDto>,
}

impl IncompleteDto {
    /// The body for `error`, when it is [`QueryError::Incomplete`].
    pub(crate) fn of(error: &ourios_querier::QueryError) -> Option<Self> {
        let ourios_querier::QueryError::Incomplete {
            tail_unavailable,
            parquet_unavailable,
        } = error
        else {
            return None;
        };
        Some(Self {
            error: ErrorDetail {
                kind: "incomplete",
                message: error.to_string(),
            },
            tail_unavailable: tail_unavailable
                .iter()
                .map(|&group| TailGroupDto { group })
                .collect(),
            parquet_unavailable: parquet_unavailable
                .iter()
                .map(|key| ObjectKeyDto { key: key.clone() })
                .collect(),
        })
    }
}

#[derive(Serialize)]
struct AggregateGroupDto {
    /// One entry per `by` term in query order; empty for a bare aggregation
    /// with no `by` (a `count` or a scalar `sum`/`min`/`max`/`avg`).
    key: Vec<String>,
    count: u64,
    /// The scalar aggregate result (`sum`/`min`/`max`/`avg`). Nested so the
    /// two facts stay distinct on the wire: outer `None` (a bare `count`) skips
    /// the field entirely; `Some(None)` (a scalar whose inputs were all NULL)
    /// serializes as `value: null`; `Some(Some(v))` as the number.
    // The nested Option is load-bearing: the three wire states above are
    // exactly absent / null / number, which a flat Option cannot express.
    #[allow(clippy::option_option)]
    #[serde(skip_serializing_if = "Option::is_none")]
    value: Option<Option<f64>>,
}

impl From<&AggregateGroup> for AggregateGroupDto {
    fn from(g: &AggregateGroup) -> Self {
        Self {
            key: g.key.clone(),
            count: g.count,
            value: g.value,
        }
    }
}

impl From<&QueryResult> for LogQueryResponse {
    fn from(r: &QueryResult) -> Self {
        Self {
            rows: r.rows,
            stats: StatsDto::from(&r.stats),
            records: r.records.iter().map(LogRowDto::from).collect(),
            aggregate: r
                .aggregate
                .as_ref()
                .map(|groups| groups.iter().map(AggregateGroupDto::from).collect()),
            tail_unavailable: r
                .tail_unavailable
                .iter()
                .map(|&group| TailGroupDto { group })
                .collect(),
            parquet_unavailable: r
                .parquet_unavailable
                .iter()
                .map(|key| ObjectKeyDto { key: key.clone() })
                .collect(),
        }
    }
}

#[derive(Serialize)]
struct LogRowDto {
    time_unix_nano: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    observed_time_unix_nano: Option<u64>,
    severity_number: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    severity_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    trace_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    span_id: Option<String>,
    flags: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    event_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    scope_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    scope_version: Option<String>,
    scope_attributes: serde_json::Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    resource_schema_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    scope_schema_url: Option<String>,
    attributes: serde_json::Value,
    resource_attributes: serde_json::Value,
    dropped_attributes_count: u32,
    template_id: u64,
    template_version: u32,
    /// The template string for `(template_id, template_version)` —
    /// beside the local key so no second `list_templates` call is
    /// needed (RFC 0050 §3.6 / RFC0050.8). Ourios-derived, so it
    /// lives here as a response field and is never injected into
    /// `attributes` (RFC 0018 fidelity). Omitted when the pair is
    /// not in the read-time registry.
    #[serde(skip_serializing_if = "Option::is_none")]
    template: Option<String>,
    /// Omitted entirely for `body_kind = Absent` rows (RFC 0025
    /// §3.2) — a missing body key, never `""`.
    #[serde(skip_serializing_if = "Option::is_none")]
    body: Option<LogBodyDto>,
}

impl From<&LogRow> for LogRowDto {
    fn from(row: &LogRow) -> Self {
        Self {
            time_unix_nano: row.time_unix_nano,
            observed_time_unix_nano: row.observed_time_unix_nano,
            severity_number: row.severity_number,
            severity_text: row.severity_text.clone(),
            trace_id: row.trace_id.as_ref().map(|b| hex(b)),
            span_id: row.span_id.as_ref().map(|b| hex(b)),
            flags: row.flags,
            event_name: row.event_name.clone(),
            scope_name: row.scope_name.clone(),
            scope_version: row.scope_version.clone(),
            scope_attributes: attributes_json(&row.scope_attributes),
            resource_schema_url: row.resource_schema_url.clone(),
            scope_schema_url: row.scope_schema_url.clone(),
            attributes: attributes_json(&row.attributes),
            resource_attributes: attributes_json(&row.resource_attributes),
            dropped_attributes_count: row.dropped_attributes_count,
            template_id: row.template_id,
            template_version: row.template_version,
            template: row.template.clone(),
            body: match &row.body {
                LogBody::Absent => None,
                other => Some(LogBodyDto::from(other)),
            },
        }
    }
}

/// The rendered body (RFC 0017 §3.4): a string body as the reconstructed line +
/// its marker, a structured body as the typed `AnyValue` (proto3-JSON).
#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum LogBodyDto {
    Rendered {
        /// The rendered line as text (UTF-8, lossy for non-UTF-8 bytes).
        line: String,
        reconstruction: &'static str,
    },
    Structured {
        value: serde_json::Value,
    },
    /// The body exists but this principal may not read it (RFC 0047 §3.4
    /// masking) — distinct from a missing `body` key (no body on the wire).
    Masked,
}

impl From<&LogBody> for LogBodyDto {
    fn from(body: &LogBody) -> Self {
        match body {
            LogBody::Rendered {
                line,
                reconstruction,
            } => Self::Rendered {
                line: String::from_utf8_lossy(line).into_owned(),
                reconstruction: match reconstruction {
                    Reconstruction::Faithful => "faithful",
                    Reconstruction::RetainedLossy => "retained_lossy",
                    // `Reconstruction` is `#[non_exhaustive]`; `RetainedVerbatim`
                    // and any future non-faithful marker serialise as
                    // `"retained_verbatim"`.
                    _ => "retained_verbatim",
                },
            },
            LogBody::Structured(value) => Self::Structured {
                value: any_value_json(value),
            },
            LogBody::Masked => Self::Masked,
            // `LogBody` is `#[non_exhaustive]`; a future body shape degrades to
            // an empty retained line rather than failing the whole response.
            // (`Absent` never reaches here — the row DTO maps it to a missing
            // `body` field before this conversion runs, RFC 0025 §3.2.)
            _ => Self::Rendered {
                line: String::new(),
                reconstruction: "retained_verbatim",
            },
        }
    }
}

#[derive(Serialize)]
pub(crate) struct DriftResponse {
    rows: Vec<DriftRowDto>,
    stats: StatsDto,
}

#[derive(Serialize)]
struct DriftRowDto {
    template_id: u64,
    widening_count: u64,
    min_old_version: u32,
    max_new_version: u32,
    first_seen_unix_nano: u64,
    last_seen_unix_nano: u64,
    /// RFC 0050 §3.3 — the template's provenance origins, in the
    /// set's stable order (`mined`, `upstream_derived`,
    /// `producer_declared`).
    provenance: Vec<&'static str>,
}

impl From<&DriftResult> for DriftResponse {
    fn from(r: &DriftResult) -> Self {
        Self {
            rows: r
                .rows
                .iter()
                .map(|row| DriftRowDto {
                    template_id: row.template_id,
                    widening_count: row.widening_count,
                    min_old_version: row.min_old_version,
                    max_new_version: row.max_new_version,
                    first_seen_unix_nano: system_time_nanos(row.first_seen),
                    last_seen_unix_nano: system_time_nanos(row.last_seen),
                    provenance: row
                        .provenance
                        .iter()
                        .map(ourios_core::audit::Provenance::as_str)
                        .collect(),
                })
                .collect(),
            stats: StatsDto::from(&r.stats),
        }
    }
}

#[derive(Serialize)]
struct ErrorBody {
    error: ErrorDetail,
}

#[derive(Serialize)]
struct ErrorDetail {
    kind: &'static str,
    message: String,
}

// ---- helpers ----

/// Decode an attribute list to its proto3-JSON value via the RFC 0005 §3.3
/// canonical encoder (the same encoding stored on disk), so the response never
/// carries an opaque JSON blob and needs no `opentelemetry-proto` serde feature.
fn attributes_json(attrs: &[ourios_core::otlp::KeyValue]) -> serde_json::Value {
    canonical::encode_attributes(attrs)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_else(|| serde_json::Value::Array(Vec::new()))
}

fn any_value_json(value: &ourios_core::otlp::AnyValue) -> serde_json::Value {
    canonical::encode_any_value(value)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or(serde_json::Value::Null)
}

fn system_time_nanos(t: SystemTime) -> u64 {
    let nanos = t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    u64::try_from(nanos).unwrap_or(u64::MAX)
}

/// Lowercase-hex encode a byte slice (proto3-JSON convention for trace/span
/// ids). No `hex` crate dependency for a handful of fixed-width ids.
fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(s, "{b:02x}");
    }
    s
}

/// Encode a query's `response` and record the query: `record_served` only
/// once the body encodes, otherwise a failure of `kind` and the logged `500`.
fn served<T: Serialize>(
    state: &QuerierState,
    kind: &'static str,
    elapsed: Duration,
    response: &T,
    record_served: impl FnOnce(),
) -> Response {
    match serde_json::to_vec(response) {
        Ok(body) => {
            record_served();
            json_ok(body)
        }
        Err(e) => {
            state.metrics.record_err(kind, elapsed, ENCODE_ERROR_TYPE);
            encode_failure(&e)
        }
    }
}

/// `200` with an encoded JSON body.
fn json_ok(body: Vec<u8>) -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        body,
    )
        .into_response()
}

/// A result that failed to encode (should not happen for these owned DTOs):
/// a logged `500` rather than a `200` with an empty body. The caller records
/// the query as failed, not as served.
fn encode_failure(error: &serde_json::Error) -> Response {
    log_exception(
        std::any::type_name::<serde_json::Error>(),
        ENCODE_ERROR_TYPE,
        &error.to_string(),
    );
    error_response(
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal",
        "failed to encode the query result",
    )
}

/// OpenTelemetry's fallback `error.type`: an encoding failure has no class
/// of its own among the query errors.
const ENCODE_ERROR_TYPE: &str = "_OTHER";

/// A `status` JSON error body `{ "error": { "kind", "message" } }` (RFC 0016
/// §3.5). `message` is Ourios-owned text — never engine internals.
/// The logs arm of the query endpoint: cap the rows, run under the
/// RFC 0047 visibility decision, record, encode.
async fn run_logs_query(
    state: &QuerierState,
    mut query: ourios_querier::dsl::ir::Query,
    tenant: &TenantId,
    now: u64,
    options: QueryOptions,
    started: Instant,
) -> Response {
    // An aggregation — `count [by …]` or a scalar `sum`/`min`/`max`/
    // `avg` — and `limit` are mutually exclusive (`compile::validate`
    // rejects the combination, RFC 0002 amendments 2026-07-15 and
    // 2026-07-23): the query answers with its grouped map, not a
    // capped row set, so the §7 default/cap limit is meaningless for
    // it and must not be injected.
    let is_aggregation = query
        .stages
        .iter()
        .any(|s| matches!(s, Stage::Count { .. } | Stage::Agg { .. }));
    if !is_aggregation {
        apply_limit(&mut query.stages, DEFAULT_LIMIT, MAX_LIMIT);
    }
    let result = state
        .querier
        .run_query_with(
            &query,
            tenant,
            now,
            state.default_window_nanos,
            None,
            options,
        )
        .await;
    let elapsed = started.elapsed();
    match result {
        Ok(result) => served(
            state,
            QUERY_KIND_LOGS,
            elapsed,
            &LogQueryResponse::from(&result),
            || state.metrics.record_logs(tenant, elapsed, &result),
        ),
        Err(e) => {
            state
                .metrics
                .record_err(QUERY_KIND_LOGS, elapsed, query_error_type(&e));
            query_error_response(&e)
        }
    }
}

/// An RFC 0047 §3.4 refusal, recorded like every pre-dispatch rejection.
/// A `400` before kind dispatch, recorded on `ourios.query.duration` (kind
/// `rejected`) with the response's error kind as `error.type`. The server
/// span stays unset: semconv leaves a server span's `4xx` to the client.
fn reject_bad_request(
    state: &QuerierState,
    gate_started: Instant,
    kind: &'static str,
    message: &str,
) -> Response {
    state
        .metrics
        .record_err(QUERY_KIND_REJECTED, gate_started.elapsed(), kind);
    error_response(StatusCode::BAD_REQUEST, kind, message)
}

fn reject_visibility(
    state: &QuerierState,
    gate_started: Instant,
    rejection: &crate::visibility::VisibilityRejection,
) -> Response {
    state.metrics.record_err(
        QUERY_KIND_REJECTED,
        gate_started.elapsed(),
        rejection.error_type,
    );
    error_response(rejection.status, rejection.kind, &rejection.message)
}

/// The query endpoint's bearer gate: `Ok(binding)` (`None` in open mode)
/// or the finished rejection response, recorded on `ourios.query.duration`
/// (kind `rejected`, RFC 0026 §3.4) with the failure class as `error.type`.
#[allow(clippy::doc_markdown)] // `Box<Response>` renders fine as prose
async fn authenticate_query(
    state: &QuerierState,
    headers: &HeaderMap,
    gate_started: Instant,
) -> Result<Option<AuthBinding>, Box<Response>> {
    let authorization = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok());
    match state.auth.authenticate(authorization).await {
        Ok(binding) => Ok(binding),
        Err(AuthError::Unauthenticated) => {
            state.metrics.record_err(
                QUERY_KIND_REJECTED,
                gate_started.elapsed(),
                "unauthenticated",
            );
            Err(Box::new(error_response(
                StatusCode::UNAUTHORIZED,
                "unauthenticated",
                "a valid bearer token is required",
            )))
        }
        // RFC 0047 §3.1: the resolver could not answer — fail closed.
        Err(AuthError::Unavailable) => {
            state.metrics.record_err(
                QUERY_KIND_REJECTED,
                gate_started.elapsed(),
                "upstream_unavailable",
            );
            Err(Box::new(error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "auth_unavailable",
                "the authorization resolver is unavailable; retry later",
            )))
        }
    }
}

fn error_response(status: StatusCode, kind: &'static str, message: &str) -> Response {
    let body = ErrorBody {
        error: ErrorDetail {
            kind,
            message: message.to_owned(),
        },
    };
    let bytes = serde_json::to_vec(&body).unwrap_or_else(|_| b"{\"error\":{}}".to_vec());
    (status, [(header::CONTENT_TYPE, "application/json")], bytes).into_response()
}

/// Map a [`QueryError`] to its HTTP response (H6): a compile/validation failure
/// is a `400`; an execution/storage failure is a `500` whose message is the
/// engine's already-scrubbed `Display` (no DataFusion/SQL text — RFC0007.3).
fn query_error_response(error: &ourios_querier::QueryError) -> Response {
    use ourios_querier::QueryError;
    match error {
        QueryError::InvalidQuery { detail } => {
            error_response(StatusCode::BAD_REQUEST, "invalid_query", detail)
        }
        // The server's header check makes `TenantRequired` unreachable, but map
        // it defensively to the same `400` rather than leak it as a 500.
        QueryError::TenantRequired => error_response(
            StatusCode::BAD_REQUEST,
            "missing_tenant",
            "the X-Ourios-Tenant header is required and must be non-empty",
        ),
        // RFC 0047 §3.4: a metadata-only reader filtered or aggregated on a
        // content column — refused, naming the column (configuration, not
        // data).
        QueryError::Forbidden { .. } => error_response(
            StatusCode::FORBIDDEN,
            "column_forbidden",
            &error.to_string(),
        ),
        // RFC 0065 B17: retryable, naming what was unread.
        QueryError::Incomplete { .. } => {
            log_server_exception(error);
            let body = IncompleteDto::of(error).map(|dto| serde_json::to_vec(&dto));
            let bytes = match body {
                Some(Ok(bytes)) => bytes,
                _ => b"{\"error\":{\"kind\":\"incomplete\"}}".to_vec(),
            };
            (
                StatusCode::SERVICE_UNAVAILABLE,
                [(header::CONTENT_TYPE, "application/json")],
                bytes,
            )
                .into_response()
        }
        // `Storage` and any future `#[non_exhaustive]` variant → a scrubbed
        // 500. `QueryError::Display` is the H6-safe surface (it withholds the
        // engine detail), so this never leaks DataFusion/SQL text.
        _ => {
            log_server_exception(error);
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                &error.to_string(),
            )
        }
    }
}

/// Semconv `http.server.request.exception`: one `ERROR` log per `5xx` the
/// server itself caused, in the request span, carrying the detail the
/// scrubbed response withholds. Without it a failed query leaves nothing to
/// debug but `error.type`.
fn log_server_exception(error: &ourios_querier::QueryError) {
    let message = match error {
        ourios_querier::QueryError::Storage { detail }
        | ourios_querier::QueryError::StoreUnavailable { detail } => detail.clone(),
        other => other.to_string(),
    };
    log_exception(
        std::any::type_name::<ourios_querier::QueryError>(),
        query_error_type(error),
        &message,
    );
}

/// `exception.type` is the Rust error type, per semconv; `error.type` is
/// the class the query metrics record, so the log joins them.
fn log_exception(exception_type: &str, error_type: &str, message: &str) {
    use ourios_core::telemetry;
    tracing::error!(
        name: telemetry::EVENT_HTTP_SERVER_REQUEST_EXCEPTION,
        {
            { telemetry::EXCEPTION_TYPE } = exception_type,
            { telemetry::ERROR_TYPE } = error_type,
            { telemetry::EXCEPTION_MESSAGE } = message,
        },
        "query failed",
    );
}

/// The `{"query": "<dsl text>"}` JSON wrapper (RFC 0016 §3.3). `deny_unknown_fields`
/// keeps the wrapper unambiguous against the structured-IR JSON: a structured
/// statement object (which carries `predicate` / `stages`, not a lone `query`
/// string) fails to parse as the wrapper and falls through to the structured
/// parser, rather than being mis-read as the wrapper.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct QueryWrapper {
    query: String,
}

#[cfg(test)]
mod tests {
    use axum::http::{HeaderMap, HeaderValue, header};

    use ourios_core::tenant::TenantId;

    use super::{
        DEFAULT_LIMIT, LogRowDto, MAX_LIMIT, Stage, Statement, TenantHeaderError, apply_limit,
        parse_body, query_error_response, tenant_from_headers,
    };

    /// An event's name, level and fields.
    type Seen = (String, tracing::Level, Vec<(String, String)>);

    /// The events a scope saw.
    #[derive(Clone, Default)]
    struct Events(std::sync::Arc<std::sync::Mutex<Vec<Seen>>>);

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Events {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _: tracing_subscriber::layer::Context<'_, S>,
        ) {
            struct Fields(Vec<(String, String)>);
            impl tracing::field::Visit for Fields {
                fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                    self.0.push((field.name().to_owned(), value.to_owned()));
                }
                fn record_debug(
                    &mut self,
                    field: &tracing::field::Field,
                    value: &dyn std::fmt::Debug,
                ) {
                    self.0.push((field.name().to_owned(), format!("{value:?}")));
                }
            }
            let mut fields = Fields(Vec::new());
            event.record(&mut fields);
            let meta = event.metadata();
            self.0
                .lock()
                .unwrap()
                .push((meta.name().to_owned(), *meta.level(), fields.0));
        }
    }

    fn events_of(f: impl FnOnce()) -> Vec<Seen> {
        use tracing_subscriber::layer::SubscriberExt as _;
        let events = Events::default();
        tracing::subscriber::with_default(tracing_subscriber::registry().with(events.clone()), f);
        events.0.lock().unwrap().clone()
    }

    /// A `500` logs one `http.server.request.exception` at `ERROR` with the
    /// storage detail the response body withholds.
    #[test]
    fn a_storage_500_logs_the_withheld_detail() {
        let error = ourios_querier::QueryError::Storage {
            detail: "list data prefix data/tenant_id=acme/: timed out".to_owned(),
        };
        let events = events_of(|| {
            let response = query_error_response(&error);
            assert_eq!(
                response.status(),
                axum::http::StatusCode::INTERNAL_SERVER_ERROR
            );
        });
        let [(name, level, fields)] = &events[..] else {
            panic!("one event: {events:?}");
        };
        assert_eq!(name, "http.server.request.exception");
        assert_eq!(*level, tracing::Level::ERROR);
        let field = |key: &str| {
            fields
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(
            field("exception.type"),
            Some(std::any::type_name::<ourios_querier::QueryError>()),
        );
        assert_eq!(field("error.type"), Some("storage"));
        assert_eq!(
            field("exception.message"),
            Some("list data prefix data/tenant_id=acme/: timed out"),
        );
    }

    /// A result that fails to encode is a server `500`: logged the same way.
    #[test]
    fn an_encoding_500_logs_the_serializer_error() {
        struct Unencodable;
        impl serde::Serialize for Unencodable {
            fn serialize<S: serde::Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
                Err(serde::ser::Error::custom("not encodable"))
            }
        }
        let events = events_of(|| {
            let error = serde_json::to_vec(&Unencodable).expect_err("unencodable");
            let response = super::encode_failure(&error);
            assert_eq!(
                response.status(),
                axum::http::StatusCode::INTERNAL_SERVER_ERROR
            );
        });
        let [(name, level, fields)] = &events[..] else {
            panic!("one event: {events:?}");
        };
        assert_eq!(name, "http.server.request.exception");
        assert_eq!(*level, tracing::Level::ERROR);
        let field = |key: &str| {
            fields
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(
            field("exception.type"),
            Some(std::any::type_name::<serde_json::Error>()),
        );
        assert_eq!(field("exception.message"), Some("not encodable"));
    }

    /// A `4xx` is the client's error: no exception log.
    #[test]
    fn a_4xx_logs_no_exception() {
        let error = ourios_querier::QueryError::InvalidQuery {
            detail: "unexpected token".to_owned(),
        };
        let events = events_of(|| {
            let response = query_error_response(&error);
            assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
        });
        assert!(events.is_empty(), "{events:?}");
    }

    fn headers(content_type: Option<&str>, tenant: Option<&str>) -> HeaderMap {
        let mut h = HeaderMap::new();
        if let Some(ct) = content_type {
            h.insert(header::CONTENT_TYPE, HeaderValue::from_str(ct).unwrap());
        }
        if let Some(t) = tenant {
            h.insert("x-ourios-tenant", HeaderValue::from_str(t).unwrap());
        }
        h
    }

    /// RFC 0025 §3.2: an absent-body row's JSON omits the `body`
    /// key entirely — a missing field, never `""` (an empty-string
    /// body is a different legal record and keeps its field).
    #[test]
    fn absent_body_row_omits_the_body_key() {
        use ourios_core::record::{BodyKind, MinedRecord};
        use ourios_querier::{LogRow, TemplateRegistry};

        let registry = TemplateRegistry::default();
        let absent = MinedRecord {
            body_kind: BodyKind::Absent,
            body: None,
            ..test_record()
        };
        let row = LogRow::from_record(&absent, &registry);
        let json = serde_json::to_value(LogRowDto::from(&row)).expect("serialize");
        assert!(
            json.as_object().is_some_and(|o| !o.contains_key("body")),
            "Absent body must omit the key: {json}",
        );

        let empty_string = MinedRecord {
            body_kind: BodyKind::String,
            body: Some(String::new()),
            lossy_flag: true,
            ..test_record()
        };
        let row = LogRow::from_record(&empty_string, &registry);
        let json = serde_json::to_value(LogRowDto::from(&row)).expect("serialize");
        assert!(
            json.as_object().is_some_and(|o| o.contains_key("body")),
            "an empty-string body keeps its field: {json}",
        );
    }

    /// RFC 0050 §3.6 / RFC0050.8: the DTO carries the template
    /// string beside the id when the registry resolves the pair,
    /// and omits the key entirely when it cannot — a missing
    /// field, never `null` or `""`.
    #[test]
    fn template_string_present_when_resolved_omitted_when_not() {
        use ourios_miner::tree::OwnedToken;
        use ourios_querier::{LogRow, TemplateRegistry};

        let mut registry = TemplateRegistry::default();
        registry.insert(
            (7, 1),
            vec![OwnedToken::Fixed("user".to_string()), OwnedToken::Wildcard],
        );

        let mut resolved = test_record();
        resolved.template_id = 7;
        resolved.template_version = 1;
        let row = LogRow::from_record(&resolved, &registry);
        let json = serde_json::to_value(LogRowDto::from(&row)).expect("serialize");
        assert_eq!(json["template"], "user <*>");

        // (0, 0) is not in the registry.
        let row = LogRow::from_record(&test_record(), &registry);
        let json = serde_json::to_value(LogRowDto::from(&row)).expect("serialize");
        assert!(
            json.as_object()
                .is_some_and(|o| !o.contains_key("template")),
            "an unresolvable pair must omit the key: {json}",
        );
    }

    /// RFC 0050 §3.3 — the drift DTO serialises the provenance set
    /// with the exact wire spellings, in the set's stable order,
    /// regardless of insertion order.
    #[test]
    fn drift_dto_serialises_provenance_in_stable_order() {
        use std::time::UNIX_EPOCH;

        use ourios_core::audit::{Provenance, ProvenanceSet};
        use ourios_querier::{DriftResult, DriftRow, QueryStats};

        use super::DriftResponse;

        let result = DriftResult {
            rows: vec![DriftRow {
                template_id: 7,
                widening_count: 3,
                min_old_version: 1,
                max_new_version: 4,
                first_seen: UNIX_EPOCH,
                last_seen: UNIX_EPOCH,
                // Inserted upstream-first; the set iterates in
                // declaration order all the same.
                provenance: ProvenanceSet::singleton(Provenance::UpstreamDerived)
                    .insert(Provenance::Mined),
            }],
            stats: QueryStats::default(),
            bytes_fetched: 0,
        };
        let json = serde_json::to_value(DriftResponse::from(&result)).expect("serialize");
        assert_eq!(
            json["rows"][0]["provenance"],
            serde_json::json!(["mined", "upstream_derived"]),
        );
    }

    /// A minimal record for the DTO tests above.
    fn test_record() -> ourios_core::record::MinedRecord {
        ourios_core::record::MinedRecord {
            tenant_id: ourios_core::tenant::TenantId::new("t"),
            template_id: 0,
            template_version: 0,
            severity_number: 9,
            severity_text: None,
            scope_name: None,
            scope_version: None,
            scope_attributes: Vec::new(),
            resource_schema_url: None,
            scope_schema_url: None,
            time_unix_nano: 1,
            observed_time_unix_nano: None,
            attributes: Vec::new(),
            dropped_attributes_count: 0,
            resource_attributes: Vec::new(),
            trace_id: None,
            span_id: None,
            flags: 0,
            event_name: None,
            body_kind: ourios_core::record::BodyKind::String,
            params: Vec::new(),
            separators: Vec::new(),
            body: Some(String::new()),
            confidence: 0.0,
            lossy_flag: true,
            ingest_position: None,
        }
    }

    #[test]
    fn tenant_header_present_absent_invalid() {
        let value = tenant_from_headers(&headers(None, Some("acme")));
        assert_eq!(value.ok().as_ref().map(TenantId::as_str), Some("acme"));
        assert!(matches!(
            tenant_from_headers(&headers(None, None)),
            Err(TenantHeaderError::Missing)
        ));
        // RFC0048.1: empty-after-trim and off-grammar values are `Invalid`
        // (a distinct kind at the surface), never conflated with absent.
        assert!(
            matches!(
                tenant_from_headers(&headers(None, Some("   "))),
                Err(TenantHeaderError::Missing)
            ),
            "present-but-empty keeps the RFC 0026 missing_tenant contract"
        );
        assert!(matches!(
            tenant_from_headers(&headers(None, Some("a/b"))),
            Err(TenantHeaderError::Invalid(_))
        ));
        // A present header whose bytes are not visible-ASCII text (an NBSP
        // is obs-text to HeaderValue) is `NotText`, never `Missing`.
        assert!(matches!(
            tenant_from_headers(&headers(None, Some("\u{a0}acme"))),
            Err(TenantHeaderError::NotText)
        ));
    }

    #[test]
    fn apply_limit_defaults_clamps_and_keeps_one() {
        // No limit → DEFAULT injected.
        let mut stages = vec![];
        apply_limit(&mut stages, DEFAULT_LIMIT, MAX_LIMIT);
        assert_eq!(stages, vec![Stage::Limit(DEFAULT_LIMIT)]);

        // Existing within cap → kept; exactly one Limit remains.
        let mut stages = vec![Stage::Limit(5)];
        apply_limit(&mut stages, DEFAULT_LIMIT, MAX_LIMIT);
        assert_eq!(stages, vec![Stage::Limit(5)]);

        // Over cap → clamped.
        let mut stages = vec![Stage::Limit(MAX_LIMIT + 1)];
        apply_limit(&mut stages, DEFAULT_LIMIT, MAX_LIMIT);
        assert_eq!(stages, vec![Stage::Limit(MAX_LIMIT)]);

        // Multiple limits → normalized to one (the clamped last), at the last
        // one's position, earlier limits dropped, non-limit stages untouched.
        let sort = Stage::Sort {
            key: "count".to_owned(),
            desc: true,
        };
        let mut stages = vec![sort.clone(), Stage::Limit(5), Stage::Limit(MAX_LIMIT + 100)];
        apply_limit(&mut stages, DEFAULT_LIMIT, MAX_LIMIT);
        assert_eq!(
            stages,
            vec![sort, Stage::Limit(MAX_LIMIT)],
            "exactly one limit (the clamped last) remains after the non-limit stage",
        );
    }

    #[test]
    fn parse_body_text_plain_and_json_modes() {
        // text/plain → the raw grammar.
        assert!(matches!(
            parse_body(&headers(Some("text/plain"), None), b"template_id == 1"),
            Ok(Statement::Logs(_)),
        ));
        // application/json `{"query": …}` wrapper → the text grammar.
        assert!(matches!(
            parse_body(
                &headers(Some("application/json"), None),
                br#"{"query": "template_id == 1"}"#,
            ),
            Ok(Statement::Logs(_)),
        ));
        // application/json structured-IR (RFC 0002 §6.4) → the structured
        // parser. A match-all predicate with no stages is the minimal valid
        // structured log query.
        assert!(matches!(
            parse_body(
                &headers(Some("application/json"), None),
                br#"{"predicate":{"const":true},"stages":[]}"#,
            ),
            Ok(Statement::Logs(_)),
        ));
        // A drift statement still routes through the grammar.
        assert!(matches!(
            parse_body(
                &headers(Some("text/plain"), None),
                b"drift from 2026-06-01T00:00:00Z to 2026-06-02T00:00:00Z",
            ),
            Ok(Statement::Drift(_)),
        ));
        // Malformed → Err (mapped to 400 by the caller).
        assert!(parse_body(&headers(Some("text/plain"), None), b"not a query").is_err());
    }

    /// RFC0069.3: a body whose stored bytes are not valid UTF-8 is marked
    /// `retained_lossy` on the wire, not passed off as `retained_verbatim`.
    #[test]
    fn a_lossy_body_is_marked_retained_lossy() {
        use ourios_miner::reconstruct::Reconstruction;
        use ourios_querier::LogBody;

        let label = |reconstruction| {
            let dto = super::LogBodyDto::from(&LogBody::Rendered {
                line: b"x".to_vec(),
                reconstruction,
            });
            serde_json::to_value(dto).expect("serialise")["reconstruction"].clone()
        };
        assert_eq!(label(Reconstruction::RetainedLossy), "retained_lossy");
        assert_eq!(label(Reconstruction::RetainedVerbatim), "retained_verbatim");
        assert_eq!(label(Reconstruction::Faithful), "faithful");
    }

    /// RFC 0065 B17: a query that could not read all its input and was
    /// required complete carries `error.type` `incomplete` on the query
    /// metrics and the exception log, not the unclassified `_OTHER`.
    #[test]
    fn an_incomplete_query_is_classified_incomplete() {
        let incomplete = ourios_querier::QueryError::Incomplete {
            tail_unavailable: vec![3],
            parquet_unavailable: Vec::new(),
        };

        assert_eq!(super::query_error_type(&incomplete), "incomplete");
    }
}
