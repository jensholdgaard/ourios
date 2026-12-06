//! RFC 0065 B17 on the query endpoint (T4b): an unread tail is named beside
//! the Parquet results, or with `require_complete` fails as a retryable
//! `503` naming it.

use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use ourios_core::tenant::TenantId;
use ourios_parquet::PromotedAttributes;
use ourios_querier::Querier;
use ourios_querier::tail::{Cuts, GroupCut, TailError, TailFuture, TailRead, TailSource};
use ourios_serving::AuthResolver;
use tower::ServiceExt as _;

const GROUP: u32 = 4;
const WINDOW: u64 = u64::MAX / 2;

/// A tail of one group, readable or not.
#[derive(Debug)]
struct Tail {
    readable: bool,
}

impl TailSource for Tail {
    fn cuts<'a>(&'a self, _: &'a TenantId) -> TailFuture<'a, Cuts> {
        Box::pin(async {
            Ok(Cuts(vec![GroupCut {
                group: GROUP,
                cut: 0,
            }]))
        })
    }

    fn read<'a>(
        &'a self,
        _: &'a TenantId,
        _: &'a Cuts,
        _: Option<(u64, u64)>,
    ) -> TailFuture<'a, TailRead> {
        let readable = self.readable;
        Box::pin(async move {
            if readable {
                Ok(TailRead::default())
            } else {
                Err(TailError::Unavailable { group: GROUP })
            }
        })
    }
}

/// The querier role's router over an empty bucket whose tail is `readable`
/// or not, with the MCP surface on; the bucket lives as long as the guard.
fn app(readable: bool) -> (tempfile::TempDir, axum::Router) {
    let bucket = tempfile::TempDir::new().expect("temp");
    let querier = Querier::new(bucket.path()).with_tail(Arc::new(Tail { readable }));
    let router = crate::querier::router_from_querier(
        querier,
        WINDOW,
        AuthResolver::static_only(None),
        true,
        &PromotedAttributes::default(),
    );
    (bucket, router)
}

/// `POST /v1/query` of the JSON `body` to a querier whose tail is `readable`
/// or not; the status and the parsed body.
async fn post(readable: bool, body: &str) -> (StatusCode, serde_json::Value) {
    let (_bucket, app) = app(readable);
    let request = Request::builder()
        .method("POST")
        .uri("/v1/query")
        .header(header::CONTENT_TYPE, "application/json")
        .header("X-Ourios-Tenant", "acme")
        .body(Body::from(body.to_owned()))
        .expect("request");
    let response = app.oneshot(request).await.expect("oneshot");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    (status, serde_json::from_slice(&bytes).expect("json"))
}

/// The default answers with what it read and names the unread tail.
#[tokio::test]
async fn an_unread_tail_is_named_beside_the_results() {
    let (status, body) = post(false, r#"{"query": "true | count"}"#).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["tail_unavailable"],
        serde_json::json!([{ "group": GROUP }])
    );
    assert!(body.get("parquet_unavailable").is_none(), "{body}");
}

/// `require_complete` fails retryably, naming the tail, with no rows.
#[tokio::test]
async fn rfc0065_14_require_complete_fails_with_503_naming_the_tail() {
    let (status, body) = post(
        false,
        r#"{"query": "true | count", "require_complete": true}"#,
    )
    .await;

    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["error"]["kind"], "incomplete");
    assert_eq!(
        body["tail_unavailable"],
        serde_json::json!([{ "group": GROUP }])
    );
    assert!(
        body.get("rows").is_none() && body.get("records").is_none(),
        "{body}"
    );
}

/// A complete answer names nothing, `require_complete` or not.
#[tokio::test]
async fn a_complete_answer_names_nothing() {
    for body in [
        r#"{"query": "true | count"}"#,
        r#"{"query": "true | count", "require_complete": true}"#,
    ] {
        let (status, response) = post(true, body).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        assert!(response.get("tail_unavailable").is_none(), "{response}");
    }
}

/// `require_complete` is a JSON boolean; anything else is refused.
#[tokio::test]
async fn require_complete_must_be_a_boolean() {
    let (status, body) = post(
        true,
        r#"{"query": "true | count", "require_complete": "yes"}"#,
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("require_complete")),
        "{body}"
    );
}

/// One JSON-RPC exchange with `/mcp`; the session it names and the
/// payload of its first non-empty event.
async fn rpc(
    app: &axum::Router,
    session: Option<&str>,
    message: serde_json::Value,
) -> (Option<String>, serde_json::Value) {
    let mut request = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header(header::HOST, "127.0.0.1");
    if let Some(id) = session {
        request = request.header("mcp-session-id", id);
    }
    let request = request
        .body(Body::from(message.to_string()))
        .expect("request");
    let response = app.clone().oneshot(request).await.expect("oneshot");
    let session = response
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    let text = String::from_utf8_lossy(&bytes);
    let payload = text
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .find(|line| !line.trim().is_empty())
        .map_or(serde_json::Value::Null, |line| {
            serde_json::from_str(line).expect("json-rpc")
        });
    (session, payload)
}

/// `query_logs` with `arguments` over a querier whose tail is `readable`
/// or not; the JSON-RPC result.
async fn query_logs(readable: bool, arguments: serde_json::Value) -> serde_json::Value {
    let (_bucket, app) = app(readable);
    let init = serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {"protocolVersion": "2025-06-18", "capabilities": {},
                   "clientInfo": {"name": "t4b", "version": "0"}}
    });
    let (session, _) = rpc(&app, None, init).await;
    let session = session.expect("session");
    let initialized = serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
    rpc(&app, Some(&session), initialized).await;
    let call = serde_json::json!({
        "jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": {"name": "query_logs", "arguments": arguments}
    });
    let (_, payload) = rpc(&app, Some(&session), call).await;
    payload["result"].clone()
}

/// The MCP `query_logs` result names an unread tail as the endpoint does.
#[tokio::test]
async fn query_logs_names_an_unread_tail() {
    let result = query_logs(
        false,
        serde_json::json!({"tenant": "acme", "query": "true | count"}),
    )
    .await;

    assert_ne!(result["isError"], true, "{result}");
    let text = result["content"][0]["text"].as_str().expect("text");
    let body: serde_json::Value = serde_json::from_str(text).expect("json");
    let named = serde_json::json!([{ "group": GROUP }]);
    assert_eq!(body["tail_unavailable"], named, "the text block");
    assert_eq!(
        result["structuredContent"]["tail_unavailable"], named,
        "the structured result (RFC 0065 §6.7)"
    );
}

/// With `require_complete`, `query_logs` is a tool error whose structured
/// content is the `incomplete` body.
#[tokio::test]
async fn rfc0065_14_query_logs_require_complete_is_a_tool_error_naming_the_tail() {
    let result = query_logs(
        false,
        serde_json::json!({"tenant": "acme", "query": "true | count", "require_complete": true}),
    )
    .await;

    assert_eq!(result["isError"], true, "{result}");
    let structured = &result["structuredContent"];
    assert_eq!(structured["error"]["kind"], "incomplete", "{result}");
    assert_eq!(
        structured["tail_unavailable"],
        serde_json::json!([{ "group": GROUP }])
    );
}

/// An MCP tool error returned as a result, as an incomplete query is, fails
/// the tool span with its `error.type`, as a protocol error does.
#[test]
fn an_incomplete_tool_result_fails_the_tool_span() {
    use rmcp::model::{CallToolResult, ErrorData};

    let incomplete = CallToolResult::structured_error(serde_json::json!({
        "error": {"kind": "incomplete", "message": "unread"},
        "tail_unavailable": [{"group": GROUP}],
    }));
    let protocol: Result<CallToolResult, ErrorData> = Err(ErrorData::internal_error("boom", None));

    assert_eq!(
        crate::mcp::failure_type(&Ok(incomplete)).as_deref(),
        Some("incomplete")
    );
    assert_eq!(
        crate::mcp::failure_type(&protocol).as_deref(),
        Some("-32603")
    );
    assert_eq!(
        crate::mcp::failure_type(&Ok(CallToolResult::structured(serde_json::json!({})))),
        None
    );
}

/// RFC 0065 B17 during an outage: the response names the Parquet it could
/// not read as `parquet_unavailable`, each entry an object key or prefix.
#[test]
fn unread_parquet_is_named_in_the_response() {
    let mut result = ourios_querier::QueryResult::default();
    result.parquet_unavailable = vec![
        "data/tenant_id=acme/".to_owned(),
        "data/tenant_id=acme/x.parquet".to_owned(),
    ];

    let body =
        serde_json::to_value(crate::querier::LogQueryResponse::from(&result)).expect("serialize");

    assert_eq!(
        body["parquet_unavailable"],
        serde_json::json!([
            { "key": "data/tenant_id=acme/" },
            { "key": "data/tenant_id=acme/x.parquet" }
        ])
    );
    assert!(body.get("tail_unavailable").is_none(), "{body}");
}

/// RFC 0065 §6.9: an answered query is recorded on `ourios.query.duration`
/// as `complete` or, naming something it could not read, `partial`; a
/// failed one carries `error.type` and no completeness.
#[test]
fn an_answer_records_its_completeness_on_the_query_duration() {
    use opentelemetry::metrics::MeterProvider as _;
    use opentelemetry_sdk::metrics::data::{
        AggregatedMetrics, MetricData, ResourceMetrics, ScopeMetrics,
    };
    use opentelemetry_sdk::metrics::{InMemoryMetricExporter, SdkMeterProvider};
    use ourios_semconv as semconv;

    let exporter = InMemoryMetricExporter::default();
    let provider = SdkMeterProvider::builder()
        .with_periodic_exporter(exporter.clone())
        .build();
    let meter = provider.meter_with_scope(ourios_core::telemetry::scope("ourios.query"));
    let metrics = crate::querier::QuerierMetrics::from_meter(&meter);
    let tenant = ourios_core::tenant::TenantId::new("acme");
    let complete = ourios_querier::QueryResult::default();
    let mut partial = ourios_querier::QueryResult::default();
    partial.tail_unavailable = vec![3];
    let took = std::time::Duration::from_millis(5);
    metrics.record_logs(&tenant, took, &complete);
    metrics.record_logs(&tenant, took, &partial);
    metrics.record_err(crate::querier::QUERY_KIND_LOGS, took, "storage");

    provider.force_flush().expect("flush");
    let finished = exporter.get_finished_metrics().expect("metrics");
    let mut recorded: Vec<(Option<String>, Option<String>, u64)> = finished
        .iter()
        .flat_map(ResourceMetrics::scope_metrics)
        .flat_map(ScopeMetrics::metrics)
        .filter(|m| m.name() == semconv::OURIOS_QUERY_DURATION)
        .flat_map(|m| match m.data() {
            AggregatedMetrics::F64(MetricData::Histogram(h)) => h
                .data_points()
                .map(|dp| {
                    let attr = |key: &str| {
                        dp.attributes()
                            .find(|kv| kv.key.as_str() == key)
                            .map(|kv| kv.value.as_str().into_owned())
                    };
                    (
                        attr(semconv::OURIOS_QUERY_COMPLETENESS),
                        attr("error.type"),
                        dp.count(),
                    )
                })
                .collect::<Vec<_>>(),
            other => panic!("query.duration is an f64 histogram: {other:?}"),
        })
        .collect();
    recorded.sort();

    assert_eq!(
        recorded,
        [
            (None, Some("storage".to_owned()), 1),
            (Some("complete".to_owned()), None, 1),
            (Some("partial".to_owned()), None, 1),
        ]
    );
}
