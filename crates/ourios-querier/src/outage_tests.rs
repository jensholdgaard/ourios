//! RFC 0065 §6.7 during an object-store outage: the Parquet is unreachable,
//! so a querier with a tail answers from the tail rows and names what it
//! could not read in `parquet_unavailable` (B17), or with `require_complete`
//! fails naming it.

use std::sync::Arc;

use ourios_core::alias::AliasMap;
use ourios_core::audit::ParamType;
use ourios_core::record::{BodyKind, IngestPosition, MinedRecord, Param};
use ourios_core::tenant::TenantId;
use ourios_parquet::{DEFAULT_ZSTD_LEVEL, PartitionKey, PromotedAttributes, Store, Writer};

use crate::tail::{Cuts, GroupCut, TailFuture, TailRead, TailSource, TailTemplate, Tailing};
use crate::test_support::{OutageStore, Switch};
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
/// cut, with the definition of their template; once armed with a switch, it
/// acts on the store as it reads, after the listing.
#[derive(Debug)]
struct Tail {
    switch: std::sync::Mutex<Option<Switch>>,
    /// What the read does to the store.
    on_read: fn(&Switch),
    /// Names no published file, so nothing is listed again before the scan.
    quiet: bool,
}

impl Default for Tail {
    fn default() -> Self {
        Self {
            switch: std::sync::Mutex::default(),
            on_read: Switch::down,
            quiet: false,
        }
    }
}

impl Tail {
    fn quiet() -> Self {
        Self {
            quiet: true,
            ..Self::default()
        }
    }

    fn arm(&self, switch: Switch) {
        *self
            .switch
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(switch);
    }
}

impl std::fmt::Debug for Switch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Switch")
    }
}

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
        if let Some(switch) = self
            .switch
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            (self.on_read)(switch);
        }
        let published = if self.quiet {
            Vec::new()
        } else {
            vec![PUBLISHED.to_owned()]
        };
        Box::pin(async {
            let rows: Vec<_> = (10..13).map(logged_in).collect();
            Ok(TailRead {
                published,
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
fn outage(tail: Tailing) -> (tempfile::TempDir, Querier, Switch) {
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
    let (_bucket, querier, down) = outage(Tailing::Read(Arc::new(Tail::default())));
    let up = run(&querier, "true | count", QueryOptions::default())
        .await
        .expect("before the outage");
    assert_eq!(up.aggregate.expect("count")[0].count, 6);
    down.down();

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
    let (_bucket, querier, down) = outage(Tailing::Read(Arc::new(Tail::default())));
    down.down();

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
    let (_bucket, querier, down) = outage(Tailing::Read(Arc::new(Tail::default())));
    down.down();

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
    down.down();

    let error = run(&querier, "true | count", QueryOptions::default())
        .await
        .expect_err("fails");

    assert!(
        matches!(error, QueryError::StoreUnavailable { .. }),
        "{error:?}"
    );
}

/// A listing the store refuses is a configuration error, never an outage:
/// it fails the query rather than answer from the tail alone.
#[tokio::test]
async fn a_denied_listing_is_not_an_outage() {
    let (_bucket, querier, switch) = outage(Tailing::Read(Arc::new(Tail::default())));
    switch.deny();

    let error = run(&querier, "true | count", QueryOptions::default())
        .await
        .expect_err("fails");

    assert!(matches!(error, QueryError::Storage { .. }), "{error:?}");
}

/// `true | count` through a store that `tail` takes down as it reads,
/// after the listing.
async fn count_through_a_mid_read_outage(tail: Tail) -> QueryResult {
    let tail = Arc::new(tail);
    let (_bucket, querier, switch) =
        outage(Tailing::Read(Arc::clone(&tail) as Arc<dyn TailSource>));
    tail.arm(switch);
    run(&querier, "true | count", QueryOptions::default())
        .await
        .expect("a partial answer")
}

/// The store going down after the listing, before the files published
/// since are listed again, still leaves the tail to answer, the Parquet
/// named as unavailable.
#[tokio::test]
async fn an_outage_during_the_relisting_keeps_the_tail_rows() {
    let result = count_through_a_mid_read_outage(Tail::default()).await;

    assert_eq!(
        result.aggregate.expect("count")[0].count,
        3,
        "the tail's rows"
    );
    assert_eq!(result.parquet_unavailable, ["data/tenant_id=a/", PUBLISHED]);
}

/// The store going down after the listing, with nothing published since
/// to list again, fails the Parquet scan: the tail still answers, the
/// Parquet named as unavailable.
#[tokio::test]
async fn an_outage_during_the_scan_keeps_the_tail_rows() {
    let result = count_through_a_mid_read_outage(Tail::quiet()).await;

    assert_eq!(
        result.aggregate.expect("count")[0].count,
        3,
        "the tail's rows"
    );
    assert_eq!(result.parquet_unavailable, ["data/tenant_id=a/"]);
}

/// During an outage `body ==` resolves against the tail's definitions
/// alone, whether the store is first found down relisting the published
/// files or listing the template map: a template only the tail holds
/// matches the rows it renders, and a line no row renders matches none
/// (RFC 0065 §6.7).
#[tokio::test]
async fn during_an_outage_body_equality_resolves_against_the_tails_templates() {
    let quiet: &[&str] = &["data/tenant_id=a/"];
    let publishing: &[&str] = &["data/tenant_id=a/", PUBLISHED];
    let cases = [
        ("user 11 logged in from 10.0.0.1", 1),
        ("user 99 logged in from 10.0.0.1", 0),
    ];
    // A quiet tail lists nothing again, so the store is first found down
    // by the template map's listing, after the tail read.
    for ((line, expected), (tail, named)) in cases.into_iter().flat_map(|case| {
        [
            (case, (Tail::default(), publishing)),
            (case, (Tail::quiet(), quiet)),
        ]
    }) {
        let tail = Arc::new(tail);
        let (_bucket, querier, switch) =
            outage(Tailing::Read(Arc::clone(&tail) as Arc<dyn TailSource>));
        tail.arm(switch);

        let result = run(
            &querier,
            &format!(r#"body == "{line}" | count"#),
            QueryOptions::default(),
        )
        .await
        .expect("a partial answer");

        assert_eq!(
            result.aggregate.expect("count")[0].count,
            expected,
            "{line}"
        );
        assert_eq!(result.parquet_unavailable, named, "{line}");
    }
}

/// A scan error is an outage only when an object-store call it carries got
/// no answer: a refused or missing object, or a decode failure, is not.
#[test]
#[ignore = "superseded: a Generic error is an outage only when no response came back (#1473, \
            maintainer decision 2026-12-06); see \
            only_a_scan_call_that_got_no_response_fails_as_unavailable"]
fn only_an_unanswered_store_call_fails_a_scan_as_unavailable() {
    use datafusion::error::DataFusionError;
    use datafusion::object_store::Error;

    let generic = || Error::Generic {
        store: "test",
        source: "unreachable".into(),
    };
    let cases = [
        (DataFusionError::ObjectStore(Box::new(generic())), true),
        (DataFusionError::External(Box::new(generic())), true),
        (
            DataFusionError::ObjectStore(Box::new(Error::PermissionDenied {
                path: "k".to_owned(),
                source: "denied".into(),
            })),
            false,
        ),
        (
            DataFusionError::ObjectStore(Box::new(Error::NotFound {
                path: "k".to_owned(),
                source: "gone".into(),
            })),
            false,
        ),
        (
            DataFusionError::ParquetError(Box::new(
                datafusion::parquet::errors::ParquetError::General("corrupt".to_owned()),
            )),
            false,
        ),
    ];
    for (error, outage) in cases {
        let shown = error.to_string();
        let classified = crate::storage_err(error);
        assert_eq!(
            matches!(classified, QueryError::StoreUnavailable { .. }),
            outage,
            "{shown}"
        );
    }
}

/// A scan the store refuses is not an outage, even when the store is
/// unreachable by the time the file set is checked again: the query fails
/// rather than answering from the tail.
#[tokio::test]
async fn a_scan_the_store_refuses_fails_rather_than_answering_from_the_tail() {
    let tail = Arc::new(Tail {
        on_read: Switch::refuse_then_down,
        ..Tail::quiet()
    });
    let (_bucket, querier, switch) =
        outage(Tailing::Read(Arc::clone(&tail) as Arc<dyn TailSource>));
    tail.arm(switch);

    let error = run(&querier, "true | count", QueryOptions::default())
        .await
        .expect_err("a refused read fails");

    assert!(
        !matches!(error, QueryError::Incomplete { .. }),
        "no tail answer: {error:?}"
    );
}

/// A scan error is an outage only when an object-store call in it got no
/// response (#1473): an answered error, whatever its status, a refusal,
/// a missing object and a decode failure are not.
#[test]
fn only_a_scan_call_that_got_no_response_fails_as_unavailable() {
    use datafusion::error::DataFusionError;
    use datafusion::object_store::Error;
    use datafusion::object_store::client::{HttpError, HttpErrorKind};

    let generic = |source: Box<dyn std::error::Error + Send + Sync>| Error::Generic {
        store: "test",
        source,
    };
    let unreached = || {
        generic(Box::new(HttpError::new(
            HttpErrorKind::Connect,
            std::io::Error::other("refused"),
        )))
    };
    let cases = [
        (DataFusionError::ObjectStore(Box::new(unreached())), true),
        (DataFusionError::External(Box::new(unreached())), true),
        (
            DataFusionError::ObjectStore(Box::new(generic(
                "Server returned non-2xx status code: 409".into(),
            ))),
            false,
        ),
        (
            DataFusionError::ObjectStore(Box::new(Error::PermissionDenied {
                path: "k".to_owned(),
                source: "denied".into(),
            })),
            false,
        ),
        (
            DataFusionError::ParquetError(Box::new(
                datafusion::parquet::errors::ParquetError::General("corrupt".to_owned()),
            )),
            false,
        ),
    ];
    for (error, outage) in cases {
        let shown = error.to_string();
        let classified = crate::storage_err(error);
        assert_eq!(
            matches!(classified, QueryError::StoreUnavailable { .. }),
            outage,
            "{shown}"
        );
    }
}
