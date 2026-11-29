//! RFC 0065 §6.7, the querier's half of the queryable tail: a tenant's
//! unpublished rows, read through a `TailSource`, are scanned beside its
//! Parquet files under the same plan, and every record counts once by its
//! ingest position (B14, B16, B18).

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use ourios_core::record::{IngestPosition, MinedRecord};
use ourios_core::tenant::TenantId;
use ourios_parquet::{DEFAULT_ZSTD_LEVEL, PartitionKey, PromotedAttributes, Store, Writer};
use ourios_querier::tail::{Cuts, GroupCut, TailError, TailFuture, TailRead, TailSource};
use ourios_querier::{LogBody, Querier, QueryError, QueryOptions, QueryResult, Visibility};

use crate::common::{DEFAULT_WINDOW_NS, NOW, TS0, kv, no_aliases, rec_with_attrs};

/// The log id both the tail and the published files stamp positions with.
const LOG: u32 = 7;
const GROUP: u32 = 0;

/// Record `seq` of tenant `tenant`, at position `seq` of the log.
fn positioned(tenant: &str, seq: u64) -> MinedRecord {
    MinedRecord {
        ingest_position: Some(IngestPosition {
            group: LOG,
            seq,
            index: 0,
        }),
        template_id: 1 + seq % 3,
        ..rec_with_attrs(
            tenant,
            TS0 + seq * 1_000,
            Vec::new(),
            vec![kv("k", "x"), kv("secret", &format!("s{seq}"))],
        )
    }
}

fn records(tenant: &str, seqs: impl IntoIterator<Item = u64>) -> Vec<MinedRecord> {
    seqs.into_iter()
        .map(|seq| positioned(tenant, seq))
        .collect()
}

/// Publish `recs` as one positioned file, as a flusher does; its key.
fn publish(store: &Store, recs: &[MinedRecord]) -> String {
    let partition = PartitionKey::derive(&recs[0]).expect("partition");
    let mut writer = Writer::open_in_with_ingest_positions(
        store,
        partition,
        DEFAULT_ZSTD_LEVEL,
        PromotedAttributes::default(),
    )
    .expect("open writer");
    writer.append_records(recs).expect("append");
    writer.close().expect("close").key
}

/// A tail that answers from memory, optionally publishing a file between
/// the listing and the read, or refusing as too old or unavailable.
#[derive(Debug, Default)]
struct FakeTail {
    rows: Vec<MinedRecord>,
    /// Published on the first read, then reported as published.
    late: Option<(Arc<Store>, Vec<MinedRecord>)>,
    late_key: Mutex<Option<String>>,
    too_old: AtomicUsize,
    unavailable: bool,
    /// Returns every tenant's rows, as a defective source would.
    leaks: bool,
    cuts: AtomicUsize,
    reads: AtomicUsize,
}

impl FakeTail {
    fn with_rows(rows: Vec<MinedRecord>) -> Self {
        Self {
            rows,
            ..Self::default()
        }
    }
}

impl TailSource for FakeTail {
    fn cuts<'a>(&'a self, _: &'a TenantId) -> TailFuture<'a, Cuts> {
        self.cuts.fetch_add(1, Ordering::SeqCst);
        Box::pin(async {
            Ok(Cuts(vec![GroupCut {
                group: GROUP,
                cut: 0,
            }]))
        })
    }

    fn read<'a>(
        &'a self,
        tenant: &'a TenantId,
        _: &'a Cuts,
        _: Option<(u64, u64)>,
    ) -> TailFuture<'a, TailRead> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            if self.unavailable {
                return Err(TailError::Unavailable { group: GROUP });
            }
            if self.too_old.load(Ordering::SeqCst) > 0 {
                self.too_old.fetch_sub(1, Ordering::SeqCst);
                return Err(TailError::TooOld { group: GROUP });
            }
            let mut late_key = self.late_key.lock().unwrap_or_else(PoisonError::into_inner);
            if let (Some((store, recs)), None) = (&self.late, late_key.as_ref()) {
                *late_key = Some(publish(store, recs));
            }
            let rows: Vec<MinedRecord> = self
                .rows
                .iter()
                .filter(|r| self.leaks || r.tenant_id == *tenant)
                .cloned()
                .collect();
            let pages = if rows.is_empty() {
                Vec::new()
            } else {
                vec![ourios_parquet::ipc::encode(&rows).expect("encode page")]
            };
            Ok(TailRead {
                published: late_key.iter().cloned().collect(),
                pages,
                templates: Vec::new(),
            })
        })
    }
}

async fn run(
    querier: &Querier,
    dsl: &str,
    visibility: Option<Visibility>,
) -> Result<QueryResult, QueryError> {
    let query = ourios_querier::dsl::parse(dsl).expect("parse DSL");
    let options = match visibility {
        Some(visibility) => QueryOptions::default().with_visibility(visibility),
        None => QueryOptions::default(),
    };
    querier
        .run_query_with(
            &query,
            &TenantId::new("a"),
            NOW,
            DEFAULT_WINDOW_NS,
            Some(&no_aliases()),
            options,
        )
        .await
}

fn counts_by_template(result: &QueryResult) -> BTreeMap<Vec<String>, u64> {
    result
        .aggregate
        .as_ref()
        .expect("a grouped count")
        .iter()
        .map(|g| (g.key.clone(), g.count))
        .collect()
}

fn seqs(result: &QueryResult) -> Vec<u64> {
    let mut seqs: Vec<u64> = result
        .records
        .iter()
        .map(|row| (row.time_unix_nano - TS0) / 1_000)
        .collect();
    seqs.sort_unstable();
    seqs
}

/// The expected grouped count of seqs `0..n`.
fn expected_by_template(n: u64) -> BTreeMap<Vec<String>, u64> {
    let mut expected = BTreeMap::new();
    for seq in 0..n {
        *expected.entry(vec![(1 + seq % 3).to_string()]).or_default() += 1;
    }
    expected
}

/// B14: a tenant whose records are all still in the tail is queryable.
#[tokio::test]
async fn a_tail_only_tenant_is_queryable() {
    let bucket = tempfile::TempDir::new().expect("temp");
    let querier =
        Querier::new(bucket.path()).with_tail(Arc::new(FakeTail::with_rows(records("a", 0..5))));

    let result = run(&querier, "true | limit 100", None)
        .await
        .expect("query");

    assert_eq!(result.rows, 5);
    assert_eq!(seqs(&result), [0, 1, 2, 3, 4]);
}

/// B16: rows in both a published file and the tail, and rows in two live
/// files holding one position, count once, in a count, a grouped count and
/// the returned rows.
#[tokio::test]
async fn every_record_counts_once_across_files_and_the_tail() {
    let bucket = tempfile::TempDir::new().expect("temp");
    let store = Store::local(bucket.path()).expect("store");
    publish(&store, &records("a", 0..10));
    publish(&store, &records("a", 6..8));
    let querier =
        Querier::new(bucket.path()).with_tail(Arc::new(FakeTail::with_rows(records("a", 5..15))));

    let rows = run(&querier, "true | limit 100", None).await.expect("rows");
    let grouped = run(&querier, "true | count by template_id", None)
        .await
        .expect("count by");

    assert_eq!(rows.rows, 15, "each position once");
    assert_eq!(seqs(&rows), (0..15).collect::<Vec<_>>());
    assert_eq!(counts_by_template(&grouped), expected_by_template(15));
}

/// §6.7 step 3: a file published between the listing and the tail read is
/// named by the read and read from the store, so its rows, no longer in the
/// tail, still count.
#[tokio::test]
async fn a_file_published_after_the_listing_is_read() {
    let bucket = tempfile::TempDir::new().expect("temp");
    let store = Arc::new(Store::local(bucket.path()).expect("store"));
    publish(&store, &records("a", 0..5));
    let tail = FakeTail {
        rows: records("a", 10..12),
        late: Some((Arc::clone(&store), records("a", 5..10))),
        ..FakeTail::default()
    };
    let querier = Querier::new(bucket.path()).with_tail(Arc::new(tail));

    let result = run(&querier, "true | limit 100", None)
        .await
        .expect("query");

    assert_eq!(seqs(&result), (0..12).collect::<Vec<_>>());
}

/// §6.7 step 3: a tail whose oldest row is above the cut the query read
/// restarts the read at step 1, cuts first.
#[tokio::test]
async fn a_too_old_cut_restarts_the_read() {
    let bucket = tempfile::TempDir::new().expect("temp");
    let tail = Arc::new(FakeTail {
        too_old: AtomicUsize::new(1),
        ..FakeTail::with_rows(records("a", 0..3))
    });
    let querier = Querier::new(bucket.path()).with_tail(Arc::clone(&tail) as Arc<dyn TailSource>);

    let result = run(&querier, "true | limit 100", None)
        .await
        .expect("query");

    assert_eq!(result.rows, 3);
    assert_eq!(
        tail.cuts.load(Ordering::SeqCst),
        2,
        "the cuts are read again"
    );
}

/// B17, until the response can name it: a tail that cannot be read fails
/// the query rather than return fewer records.
#[tokio::test]
async fn an_unreadable_tail_fails_the_query() {
    let bucket = tempfile::TempDir::new().expect("temp");
    let store = Store::local(bucket.path()).expect("store");
    publish(&store, &records("a", 0..3));
    let tail = FakeTail {
        unavailable: true,
        ..FakeTail::default()
    };
    let querier = Querier::new(bucket.path()).with_tail(Arc::new(tail));

    let error = run(&querier, "true | count", None)
        .await
        .expect_err("fails");

    assert!(
        matches!(error, QueryError::TailUnavailable { group: GROUP }),
        "{error:?}"
    );
}

/// B18 and RFC0065.13's query half: tail rows go through the same plan, so a
/// tenant sees only its rows, even from a source that returns another's,
/// and a masked attribute is masked as in Parquet.
#[tokio::test]
async fn tail_rows_keep_tenancy_and_masking() {
    let bucket = tempfile::TempDir::new().expect("temp");
    let mut rows = records("a", 0..3);
    rows.extend(records("b", 10..13));
    let tail = FakeTail {
        leaks: true,
        ..FakeTail::with_rows(rows)
    };
    let querier = Querier::new(bucket.path()).with_tail(Arc::new(tail));
    let masked = Visibility::Masked {
        content_columns: vec!["body".to_owned(), "attr.secret".to_owned()],
    };

    let result = run(&querier, "true | limit 100", Some(masked))
        .await
        .expect("query");

    assert_eq!(seqs(&result), [0, 1, 2], "only tenant a's rows");
    for row in &result.records {
        assert_eq!(row.body, LogBody::Masked);
        let secret = row
            .attributes
            .iter()
            .find(|kv| kv.key == "secret")
            .expect("key kept");
        assert!(secret.value.is_none(), "masked as in Parquet");
    }
}
