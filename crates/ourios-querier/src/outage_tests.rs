//! RFC 0065 §6.7 during an object-store outage: the Parquet is unreachable,
//! so a querier with a tail answers from the tail rows and names what it
//! could not read in `parquet_unavailable` (B17), or with `require_complete`
//! fails naming it.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use ourios_core::alias::AliasMap;
use ourios_core::audit::ParamType;
use ourios_core::record::{BodyKind, IngestPosition, MinedRecord, Param};
use ourios_core::tenant::TenantId;
use ourios_parquet::{DEFAULT_ZSTD_LEVEL, PartitionKey, PromotedAttributes, Store, Writer};

use crate::tail::{Cuts, GroupCut, TailFuture, TailRead, TailSource, TailTemplate, Tailing};
use crate::test_support::OutageStore;
use crate::{Backend, LogBody, Querier, QueryError, QueryOptions, QueryResult};

/// 2026-04-02T10:58:00 UTC.
const TS0: u64 = 1_775_127_480_000_000_000;
const NOW: u64 = TS0 + 60_000_000_000;
const WINDOW: u64 = 3_600_000_000_000;
const LOGGED_IN: &str = "user <*> logged in from <*>";
const PUBLISHED: &str = "data/tenant_id=a/published-above-the-cut.parquet";

/// A faithfully mined `user <seq> logged in from 10.0.0.1` row of tenant
/// `a` at position `seq`.
fn logged_in(seq: u64) -> MinedRecord {
    let param = |value: String| Param {
        type_tag: ParamType::Str,
        value,
    };
    MinedRecord {
        tenant_id: TenantId::new("a"),
        template_id: 1,
        template_version: 1,
        severity_number: 9,
        severity_text: None,
        scope_name: None,
        scope_version: None,
        scope_attributes: Vec::new(),
        resource_schema_url: None,
        scope_schema_url: None,
        time_unix_nano: TS0 + seq,
        observed_time_unix_nano: None,
        attributes: Vec::new(),
        dropped_attributes_count: 0,
        resource_attributes: Vec::new(),
        trace_id: None,
        span_id: None,
        flags: 0,
        event_name: None,
        body_kind: BodyKind::String,
        params: vec![param(seq.to_string()), param("10.0.0.1".to_owned())],
        separators: ["", " ", " ", " ", " ", " ", ""]
            .map(str::to_owned)
            .to_vec(),
        body: None,
        confidence: 1.0,
        lossy_flag: false,
        ingest_position: Some(IngestPosition {
            group: 7,
            seq,
            index: 0,
        }),
    }
}

/// A tail serving rows 10 to 12 and naming one file published above its
/// cut, with the definition of their template.
#[derive(Debug)]
struct Tail;

impl TailSource for Tail {
    fn cuts<'a>(&'a self, _: &'a TenantId) -> TailFuture<'a, Cuts> {
        Box::pin(async { Ok(Cuts(vec![GroupCut { group: 0, cut: 10 }])) })
    }

    fn read<'a>(
        &'a self,
        _: &'a TenantId,
        _: &'a Cuts,
        _: Option<(u64, u64)>,
    ) -> TailFuture<'a, TailRead> {
        Box::pin(async {
            let rows: Vec<_> = (10..13).map(logged_in).collect();
            Ok(TailRead {
                published: vec![PUBLISHED.to_owned()],
                pages: vec![ourios_parquet::ipc::encode(&rows).expect("encode")],
                templates: vec![TailTemplate {
                    template_id: 1,
                    template_version: 1,
                    template: LOGGED_IN.to_owned(),
                }],
            })
        })
    }
}

/// Rows 0 to 2 published, and a querier over the store behind an outage
/// switch, reading `tail`; the bucket lives as long as the guard.
fn outage(tail: Tailing) -> (tempfile::TempDir, Querier, Arc<AtomicBool>) {
    let bucket = tempfile::TempDir::new().expect("temp");
    let local = Store::local(bucket.path()).expect("store");
    let published: Vec<_> = (0..3).map(logged_in).collect();
    let partition = PartitionKey::derive(&published[0]).expect("partition");
    let mut writer = Writer::open_in_with_ingest_positions(
        &local,
        partition,
        DEFAULT_ZSTD_LEVEL,
        PromotedAttributes::default(),
    )
    .expect("writer");
    writer.append_records(&published).expect("append");
    writer.close().expect("close");
    let mut switch = None;
    let store = local.wrap_backend(|inner| {
        let (store, down) = OutageStore::new(inner);
        switch = Some(down);
        Arc::new(store)
    });
    let querier = Querier {
        backend: Backend::Remote(store),
        promoted: PromotedAttributes::default(),
        template_maps: Arc::default(),
        tail,
    };
    (bucket, querier, switch.expect("switch"))
}

async fn run(
    querier: &Querier,
    dsl: &str,
    options: QueryOptions,
) -> Result<QueryResult, QueryError> {
    let query = crate::dsl::parse(dsl).expect("parse DSL");
    querier
        .run_query_with(
            &query,
            &TenantId::new("a"),
            NOW,
            WINDOW,
            Some(&AliasMap::default()),
            options,
        )
        .await
}

/// RFC0065.21's query half: with the store down, the tail's rows answer,
/// and the listing it could not take and the file published above the cut
/// are named, so nothing is silently missing.
#[tokio::test]
async fn during_an_outage_the_tail_answers_and_the_parquet_is_named() {
    let (_bucket, querier, down) = outage(Tailing::Read(Arc::new(Tail)));
    let up = run(&querier, "true | count", QueryOptions::default())
        .await
        .expect("before the outage");
    assert_eq!(up.aggregate.expect("count")[0].count, 6);
    down.store(true, Ordering::SeqCst);

    let result = run(&querier, "true | count", QueryOptions::default())
        .await
        .expect("during the outage");

    assert_eq!(
        result.aggregate.expect("count")[0].count,
        3,
        "the tail's rows"
    );
    assert_eq!(result.parquet_unavailable, ["data/tenant_id=a/", PUBLISHED]);
    assert!(result.tail_unavailable.is_empty());
}

/// During an outage the template map cannot be read: the tail's rows
/// render from the definitions the tail sends with them (§6.7).
#[tokio::test]
async fn during_an_outage_tail_rows_render_from_the_tails_templates() {
    let (_bucket, querier, down) = outage(Tailing::Read(Arc::new(Tail)));
    down.store(true, Ordering::SeqCst);

    let result = run(&querier, "true | limit 10", QueryOptions::default())
        .await
        .expect("during the outage");

    let mut lines: Vec<_> = result
        .records
        .iter()
        .map(|row| match &row.body {
            LogBody::Rendered { line, .. } => String::from_utf8_lossy(line).into_owned(),
            other => format!("{other:?}"),
        })
        .collect();
    lines.sort();
    assert_eq!(
        lines,
        [
            "user 10 logged in from 10.0.0.1",
            "user 11 logged in from 10.0.0.1",
            "user 12 logged in from 10.0.0.1"
        ]
    );
}

/// With `require_complete`, an outage fails the query naming the Parquet
/// it could not read.
#[tokio::test]
async fn require_complete_fails_an_outage_naming_the_parquet() {
    let (_bucket, querier, down) = outage(Tailing::Read(Arc::new(Tail)));
    down.store(true, Ordering::SeqCst);

    let error = run(
        &querier,
        "true | count",
        QueryOptions::default().with_require_complete(),
    )
    .await
    .expect_err("incomplete");

    assert!(
        matches!(
            &error,
            QueryError::Incomplete { tail_unavailable, parquet_unavailable }
                if tail_unavailable.is_empty()
                    && parquet_unavailable == &["data/tenant_id=a/", PUBLISHED]
        ),
        "{error:?}"
    );
}

/// A querier that reads no tail has nothing to answer from during an
/// outage: the listing's failure fails the query, as before.
#[tokio::test]
async fn without_a_tail_an_outage_fails_the_query() {
    let (_bucket, querier, down) = outage(Tailing::Off);
    down.store(true, Ordering::SeqCst);

    let error = run(&querier, "true | count", QueryOptions::default())
        .await
        .expect_err("fails");

    assert!(matches!(error, QueryError::Storage { .. }), "{error:?}");
}
