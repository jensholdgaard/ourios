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
use ourios_querier::tail::{
    Cuts, GroupCut, NoTailCheck, TailError, TailFuture, TailRead, TailSource, TailTemplate,
};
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
    /// Pages returned as they are, after those built from `rows`.
    raw_pages: Vec<Vec<u8>>,
    /// The template definitions returned with the rows.
    templates: Vec<TailTemplate>,
    /// Audit events written to this bucket before the late file is
    /// published, as a flush publishes its templates first.
    late_audit: Option<(std::path::PathBuf, Vec<ourios_core::audit::AuditEvent>)>,
    cuts: AtomicUsize,
    reads: AtomicUsize,
    /// Audited and published when the cuts are read: after the query
    /// compiled, before its listing.
    at_cuts: Option<(
        std::path::PathBuf,
        Vec<ourios_core::audit::AuditEvent>,
        Vec<MinedRecord>,
    )>,
    /// The cuts fail, naming this group.
    cuts_unavailable: Option<u32>,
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
        if self.cuts.fetch_add(1, Ordering::SeqCst) == 0
            && let Some((bucket, events, recs)) = &self.at_cuts
        {
            crate::common::write_audit(bucket, events);
            publish(&Store::local(bucket).expect("store"), recs);
        }
        let unavailable = self.cuts_unavailable;
        Box::pin(async move {
            if let Some(group) = unavailable {
                return Err(TailError::Unavailable { group });
            }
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
                if let Some((bucket, events)) = &self.late_audit {
                    crate::common::write_audit(bucket, events);
                }
                *late_key = Some(publish(store, recs));
            }
            let rows: Vec<MinedRecord> = self
                .rows
                .iter()
                .filter(|r| self.leaks || r.tenant_id == *tenant)
                .cloned()
                .collect();
            let mut pages = if rows.is_empty() {
                Vec::new()
            } else {
                vec![ourios_parquet::ipc::encode(&rows).expect("encode page")]
            };
            pages.extend(self.raw_pages.iter().cloned());
            Ok(TailRead {
                published: late_key.iter().cloned().collect(),
                pages,
                templates: self.templates.clone(),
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
#[ignore = "superseded by RFC 0065 T4 (B17): an unreadable tail is reported beside the \
            Parquet results, or fails only with require_complete; see \
            an_unreadable_tail_is_reported_beside_the_parquet_results"]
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

/// `batch` as one Arrow IPC stream page.
fn ipc_page(batch: &datafusion::arrow::record_batch::RecordBatch) -> Vec<u8> {
    let mut page = Vec::new();
    let mut writer =
        datafusion::arrow::ipc::writer::StreamWriter::try_new(&mut page, &batch.schema())
            .expect("writer");
    writer.write(batch).expect("write");
    writer.finish().expect("finish");
    drop(writer);
    page
}

/// RFC 0069 §3.2 on the tail: a tail row with a cell that does not decode
/// is degraded when its row is returned, as a file's row is: its attributes
/// become the reserved attribute, its non-UTF-8 body comes back lossy, and
/// both are counted. A count over it does not fail.
#[tokio::test]
async fn a_tail_row_with_an_undecodable_cell_degrades_as_a_files_does() {
    use crate::rfc0069_fixture as fixture;
    use ourios_miner::reconstruct::Reconstruction;
    use ourios_parquet::columns;

    let rows: Vec<MinedRecord> = (0..3)
        .map(|i| MinedRecord {
            ingest_position: Some(IngestPosition {
                group: LOG,
                seq: i,
                index: 0,
            }),
            ..fixture::record(i)
        })
        .collect();
    let batch = ourios_parquet::mined_records_to_batch(&rows).expect("batch");
    let batch = fixture::corrupt(
        &batch,
        columns::ATTRIBUTES,
        1,
        fixture::BAD_ATTRIBUTES.as_bytes(),
    );
    let batch = fixture::corrupt(&batch, columns::BODY, 2, fixture::NOT_UTF8);
    let tail = FakeTail {
        raw_pages: vec![ipc_page(&batch)],
        ..FakeTail::default()
    };
    let bucket = tempfile::TempDir::new().expect("temp");
    let querier = Querier::new(bucket.path()).with_tail(Arc::new(tail));

    let count = run(&querier, "true | count", None).await.expect("count");
    let rows = run(&querier, "true | limit 10", None).await.expect("rows");

    assert_eq!(count.aggregate.expect("count")[0].count, 3);
    let at = |i: u64| {
        rows.records
            .iter()
            .find(|row| row.time_unix_nano == fixture::TS0 + i)
            .expect("row")
    };
    assert_eq!(
        at(1).attributes,
        vec![fixture::kv(
            ourios_semconv::OURIOS_ATTRIBUTE_UNDECODABLE,
            fixture::BAD_ATTRIBUTES
        )]
    );
    assert_eq!(
        at(2).body,
        LogBody::Rendered {
            line: String::from_utf8_lossy(fixture::NOT_UTF8)
                .into_owned()
                .into_bytes(),
            reconstruction: Reconstruction::RetainedLossy,
        }
    );
    let cells = rows.stats.undecodable_cells;
    assert_eq!((cells.attributes, cells.body), (1, 1));
}

/// `batch` with `column`'s cells replaced by `cells`.
fn with_column(
    batch: &datafusion::arrow::record_batch::RecordBatch,
    column: &str,
    cells: datafusion::arrow::array::ArrayRef,
) -> datafusion::arrow::record_batch::RecordBatch {
    let index = batch.schema().index_of(column).expect("column");
    let mut arrays = batch.columns().to_vec();
    arrays[index] = cells;
    datafusion::arrow::record_batch::RecordBatch::try_new(batch.schema(), arrays).expect("batch")
}

/// A tail row a writer would refuse is still read as a file's would be: the
/// tail's columns are scanned as they arrive, with no writer check. Here a
/// lossy string row has no body and a clean one has too few separators; a
/// count and a rows query over them both answer.
#[tokio::test]
async fn a_tail_row_a_writer_would_refuse_is_still_read() {
    use std::sync::Arc as StdArc;

    use crate::rfc0069_fixture as fixture;
    use datafusion::arrow::array::{BinaryArray, BooleanArray};
    use ourios_parquet::columns;

    let rows: Vec<MinedRecord> = (0..3)
        .map(|i| MinedRecord {
            ingest_position: Some(IngestPosition {
                group: LOG,
                seq: i,
                index: 0,
            }),
            ..fixture::record(i)
        })
        .collect();
    let batch = ourios_parquet::mined_records_to_batch(&rows).expect("batch");
    let bodies: BinaryArray = vec![Some(&b"line 0"[..]), None, Some(&b"line 2"[..])]
        .into_iter()
        .collect();
    let batch = with_column(&batch, columns::BODY, StdArc::new(bodies));
    let lossy = BooleanArray::from(vec![true, true, false]);
    let batch = with_column(&batch, columns::LOSSY_FLAG, StdArc::new(lossy));
    let tail = FakeTail {
        raw_pages: vec![ipc_page(&batch)],
        ..FakeTail::default()
    };
    let bucket = tempfile::TempDir::new().expect("temp");
    let querier = Querier::new(bucket.path()).with_tail(Arc::new(tail));

    let count = run(&querier, "true | count", None).await.expect("count");
    let rows = run(&querier, "true | limit 10", None).await.expect("rows");

    assert_eq!(count.aggregate.expect("count")[0].count, 3);
    assert_eq!(rows.records.len(), 3, "every row returned");
}

/// §6.7 lets any tail replica serve any page, so pages from replicas on
/// different releases can differ in schema. A page holding a column
/// another lacks is joined by name, the missing column read as `NULL`.
#[tokio::test]
async fn pages_with_different_schemas_are_read_together() {
    use std::sync::Arc as StdArc;

    use datafusion::arrow::array::StringArray;
    use datafusion::arrow::datatypes::{DataType, Field, Schema};
    use datafusion::arrow::record_batch::RecordBatch;

    let plain = ourios_parquet::mined_records_to_batch(&records("a", 0..2)).expect("batch");
    let wider = ourios_parquet::mined_records_to_batch(&records("a", 2..4)).expect("batch");
    let mut fields: Vec<Field> = wider
        .schema()
        .fields()
        .iter()
        .map(|f| f.as_ref().clone())
        .collect();
    fields.push(Field::new("future_column", DataType::Utf8, true));
    let mut arrays = wider.columns().to_vec();
    arrays.push(StdArc::new(StringArray::from(vec![Some("v"), None])));
    let wider = RecordBatch::try_new(StdArc::new(Schema::new(fields)), arrays).expect("batch");
    let tail = FakeTail {
        raw_pages: vec![ipc_page(&plain), ipc_page(&wider)],
        ..FakeTail::default()
    };
    let bucket = tempfile::TempDir::new().expect("temp");
    let querier = Querier::new(bucket.path()).with_tail(Arc::new(tail));

    let result = run(&querier, "true | limit 10", None).await.expect("query");

    assert_eq!(seqs(&result), [0, 1, 2, 3]);
}

const LOGGED_IN: &str = "user <*> logged in from <*>";

/// A faithfully mined `user <user> logged in from <ip>` row of template
/// `template_id`, at position `seq`.
fn logged_in(template_id: u64, seq: u64, user: &str, ip: &str) -> MinedRecord {
    use ourios_core::audit::ParamType;
    use ourios_core::record::Param;
    let param = |value: &str| Param {
        type_tag: ParamType::Str,
        value: value.to_owned(),
    };
    MinedRecord {
        template_id,
        params: vec![param(user), param(ip)],
        separators: ["", " ", " ", " ", " ", " ", ""]
            .map(str::to_owned)
            .to_vec(),
        body: None,
        lossy_flag: false,
        confidence: 1.0,
        ..positioned("a", seq)
    }
}

/// A tail whose rows use template 9, which only the tail holds.
fn tail_minted() -> FakeTail {
    FakeTail {
        rows: vec![
            logged_in(9, 0, "4711", "10.0.0.3"),
            logged_in(9, 1, "4712", "10.0.0.9"),
        ],
        templates: vec![TailTemplate {
            template_id: 9,
            template_version: 1,
            template: LOGGED_IN.to_owned(),
        }],
        ..FakeTail::default()
    }
}

/// RFC 0065 §6.7: a tail row whose template the stored map does not hold
/// yet renders from the definition the tail sends with it.
#[tokio::test]
async fn a_tail_row_renders_from_the_tails_template() {
    use ourios_miner::reconstruct::Reconstruction;

    let bucket = tempfile::TempDir::new().expect("temp");
    let querier = Querier::new(bucket.path()).with_tail(Arc::new(tail_minted()));

    let result = run(&querier, "true | limit 10", None).await.expect("query");

    let mut rows: Vec<_> = result.records.iter().collect();
    rows.sort_by_key(|row| row.time_unix_nano);
    let lines: Vec<LogBody> = rows.iter().map(|row| row.body.clone()).collect();
    let faithful = |line: &str| LogBody::Rendered {
        line: line.as_bytes().to_vec(),
        reconstruction: Reconstruction::Faithful,
    };
    assert_eq!(
        lines,
        [
            faithful("user 4711 logged in from 10.0.0.3"),
            faithful("user 4712 logged in from 10.0.0.9")
        ]
    );
}

/// RFC 0065 §6.7: `body ==` resolves against the tail's templates too, so
/// a tail row with a template the stored map lacks is matched.
#[tokio::test]
async fn body_equality_matches_a_tail_row_by_the_tails_template() {
    let bucket = tempfile::TempDir::new().expect("temp");
    let querier = Querier::new(bucket.path()).with_tail(Arc::new(tail_minted()));

    let hit = run(
        &querier,
        r#"body == "user 4711 logged in from 10.0.0.3" | limit 10"#,
        None,
    )
    .await
    .expect("query");
    let miss = run(
        &querier,
        r#"body == "user 4711 logged in from 10.0.0.9" | limit 10"#,
        None,
    )
    .await
    .expect("query");

    assert_eq!(seqs(&hit), [0]);
    assert_eq!(miss.rows, 0);
}

/// RFC 0065 §6.7: the querier acquires its map after the tail's read point,
/// so a file published between the listing and the read, its template
/// audited first as a flush does, is matched by `body ==`.
#[tokio::test]
async fn body_equality_matches_a_file_published_during_the_read() {
    use ourios_core::audit::{AuditEvent, AuditPayload, TemplateChange, hash_triggering_line};

    let bucket = tempfile::TempDir::new().expect("temp");
    let store = Arc::new(Store::local(bucket.path()).expect("store"));
    let created = AuditEvent {
        tenant_id: TenantId::new("a"),
        timestamp: crate::common::at(TS0),
        payload: AuditPayload::Template {
            template_id: 8,
            triggering_line_hash: hash_triggering_line(LOGGED_IN.as_bytes()),
            triggering_line_sample: None,
            change: TemplateChange::Created {
                new_template: LOGGED_IN.to_owned(),
            },
        },
    };
    let tail = FakeTail {
        late: Some((
            Arc::clone(&store),
            vec![logged_in(8, 5, "4711", "10.0.0.3")],
        )),
        late_audit: Some((bucket.path().to_path_buf(), vec![created])),
        ..FakeTail::default()
    };
    let querier = Querier::new(bucket.path()).with_tail(Arc::new(tail));

    let result = run(
        &querier,
        r#"body == "user 4711 logged in from 10.0.0.3" | limit 10"#,
        None,
    )
    .await
    .expect("query");

    assert_eq!(seqs(&result), [5]);
}

/// RFC 0065 §6.7: with a tail, rendering never reuses a map acquired at
/// compile time. A `resolves_to` query acquires one before the read; a file
/// published during the read, its template audited first, still renders
/// from a map acquired after the read point, though the tail sends no
/// definitions.
#[tokio::test]
async fn a_compile_time_map_is_not_reused_to_render_after_the_read() {
    use ourios_core::audit::{AuditEvent, AuditPayload, TemplateChange, hash_triggering_line};
    use ourios_miner::reconstruct::Reconstruction;

    let bucket = tempfile::TempDir::new().expect("temp");
    let store = Arc::new(Store::local(bucket.path()).expect("store"));
    let created = AuditEvent {
        tenant_id: TenantId::new("a"),
        timestamp: crate::common::at(TS0),
        payload: AuditPayload::Template {
            template_id: 8,
            triggering_line_hash: hash_triggering_line(LOGGED_IN.as_bytes()),
            triggering_line_sample: None,
            change: TemplateChange::Created {
                new_template: LOGGED_IN.to_owned(),
            },
        },
    };
    let tail = FakeTail {
        late: Some((
            Arc::clone(&store),
            vec![logged_in(8, 5, "4711", "10.0.0.3")],
        )),
        late_audit: Some((bucket.path().to_path_buf(), vec![created])),
        ..FakeTail::default()
    };
    let querier = Querier::new(bucket.path()).with_tail(Arc::new(tail));
    let query = ourios_querier::dsl::parse("resolves_to(8) | limit 10").expect("parse");

    let result = querier
        .run_query_with(
            &query,
            &TenantId::new("a"),
            NOW,
            DEFAULT_WINDOW_NS,
            None,
            QueryOptions::default(),
        )
        .await
        .expect("query");

    let bodies: Vec<LogBody> = result.records.iter().map(|row| row.body.clone()).collect();
    assert_eq!(
        bodies,
        [LogBody::Rendered {
            line: b"user 4711 logged in from 10.0.0.3".to_vec(),
            reconstruction: Reconstruction::Faithful,
        }]
    );
}

/// A tail whose replicated layout cannot be read, so no group is known.
#[derive(Debug)]
struct NoLayout;

impl TailSource for NoLayout {
    fn cuts<'a>(&'a self, _: &'a TenantId) -> TailFuture<'a, Cuts> {
        Box::pin(async { Err(TailError::LayoutUnavailable) })
    }

    fn read<'a>(
        &'a self,
        _: &'a TenantId,
        _: &'a Cuts,
        _: Option<(u64, u64)>,
    ) -> TailFuture<'a, TailRead> {
        Box::pin(async { Ok(TailRead::default()) })
    }
}

/// RFC 0065 §3.8: a querier that cannot read the replicated layout knows
/// no group's tail, so the query fails rather than answer without it.
#[tokio::test]
async fn an_unreadable_layout_fails_the_query() {
    let bucket = tempfile::TempDir::new().expect("temp");
    let store = Store::local(bucket.path()).expect("store");
    publish(&store, &records("a", 0..3));
    let querier = Querier::new(bucket.path()).with_tail(Arc::new(NoLayout));

    let error = run(&querier, "true | count", None)
        .await
        .expect_err("fails");

    assert!(
        matches!(error, QueryError::TailLayoutUnavailable),
        "{error:?}"
    );
}

/// A store check for a querier with no tail, answering `answer` and
/// counting its calls.
#[derive(Debug)]
struct StoreCheck {
    answer: Result<(), TailError>,
    calls: AtomicUsize,
}

impl StoreCheck {
    fn answering(answer: Result<(), TailError>) -> Arc<Self> {
        Arc::new(Self {
            answer,
            calls: AtomicUsize::new(0),
        })
    }
}

impl NoTailCheck for StoreCheck {
    fn check(&self) -> TailFuture<'_, ()> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let answer = self.answer.clone();
        Box::pin(async move { answer })
    }
}

fn drift() -> ourios_querier::dsl::DriftQuery {
    match ourios_querier::dsl::parse_statement("drift from -1h to now").expect("parse drift") {
        ourios_querier::dsl::Statement::Drift(drift) => drift,
        ourios_querier::dsl::Statement::Logs(_) => panic!("a drift statement"),
    }
}

/// RFC 0065 §3.8: a querier without a tail checks before every query that
/// the store holds no replicated WAL, caching no absence, and answers as
/// before while it holds none.
#[tokio::test]
async fn a_querier_without_a_tail_checks_the_store_before_every_query() {
    let bucket = tempfile::TempDir::new().expect("temp");
    let store = Store::local(bucket.path()).expect("store");
    publish(&store, &records("a", 0..3));
    let check = StoreCheck::answering(Ok(()));
    let querier = Querier::new(bucket.path()).with_no_tail_check(check.clone());

    for _ in 0..2 {
        let result = run(&querier, "true | count", None).await.expect("query");
        assert_eq!(result.aggregate.expect("count")[0].count, 3);
    }
    querier
        .run_drift(&drift(), &TenantId::new("a"), NOW)
        .await
        .expect("drift");

    assert_eq!(check.calls.load(Ordering::SeqCst), 3, "one check per query");
}

/// RFC 0065 §3.8: once the store holds a replicated WAL, a querier without
/// a tail fails every query, drift included, rather than answer without
/// the acknowledged records not yet published; a check the store cannot
/// answer fails the query too.
#[tokio::test]
async fn a_querier_without_a_tail_fails_once_the_store_is_replicated() {
    let bucket = tempfile::TempDir::new().expect("temp");
    let store = Store::local(bucket.path()).expect("store");
    publish(&store, &records("a", 0..3));
    let replicated = Querier::new(bucket.path())
        .with_no_tail_check(StoreCheck::answering(Err(TailError::NotConfigured)));
    let unreadable = Querier::new(bucket.path())
        .with_no_tail_check(StoreCheck::answering(Err(TailError::LayoutUnavailable)));

    let error = run(&replicated, "true | count", None)
        .await
        .expect_err("fails");
    assert!(matches!(error, QueryError::TailNotConfigured), "{error:?}");
    let error = replicated
        .run_drift(&drift(), &TenantId::new("a"), NOW)
        .await
        .expect_err("drift fails");
    assert!(matches!(error, QueryError::TailNotConfigured), "{error:?}");
    let error = run(&unreadable, "true | count", None)
        .await
        .expect_err("fails");
    assert!(
        matches!(error, QueryError::TailLayoutUnavailable),
        "{error:?}"
    );
}

/// RFC 0065 §6.7 step 4 (B16, B19): two live files holding the same
/// positions, a replay after a failover, count each record once, while a
/// third file sharing none is scanned beside them.
#[tokio::test]
async fn files_sharing_positions_count_once_beside_one_that_shares_none() {
    let bucket = tempfile::TempDir::new().expect("temp");
    let store = Store::local(bucket.path()).expect("store");
    publish(&store, &records("a", 0..5));
    publish(&store, &records("a", 3..8));
    publish(&store, &records("a", 20..23));
    let querier = Querier::new(bucket.path());

    let count = run(&querier, "true | count", None).await.expect("query");

    assert_eq!(count.aggregate.expect("count")[0].count, 8 + 3);
}

/// A tail row carrying `input_tokens` as an integer.
fn with_tokens(seq: u64, tokens: i64) -> MinedRecord {
    use ourios_core::otlp::any_value::Value;
    use ourios_core::otlp::{AnyValue, KeyValue};

    let mut record = positioned("a", seq);
    record.attributes.push(KeyValue {
        key: "input_tokens".to_owned(),
        value: Some(AnyValue {
            value: Some(Value::IntValue(tokens)),
        }),
        ..Default::default()
    });
    record
}

/// RFC 0065 §6.7 with RFC 0042: a newly promoted column only the tail
/// carries filters numerically across files and tail alike, as one scan
/// of both would. The files written before the promotion read it as
/// absent, whichever side of the dedup split they land on.
#[tokio::test]
async fn a_promotion_only_the_tail_carries_filters_across_files_and_tail() {
    use ourios_parquet::{PromotedClass, PromotedKey};

    let bucket = tempfile::TempDir::new().expect("temp");
    let store = Store::local(bucket.path()).expect("store");
    publish(&store, &records("a", 0..3));
    publish(&store, &records("a", 3..6));
    let tail = FakeTail::with_rows(vec![with_tokens(10, 20), with_tokens(11, 5)]);
    let promoted = PromotedAttributes::new_typed(
        [],
        [PromotedKey {
            key: "input_tokens".into(),
            class: PromotedClass::I64,
        }],
    );
    let querier = Querier::new(bucket.path())
        .with_promoted_attributes(promoted)
        .with_tail(Arc::new(tail));

    let count = run(&querier, "attr.input_tokens >= 10 | count", None)
        .await
        .expect("a numeric filter on the promoted column");

    assert_eq!(count.aggregate.expect("count")[0].count, 1);
}

/// `query` with `options`, for tenant "a".
async fn run_with(
    querier: &Querier,
    dsl: &str,
    options: QueryOptions,
) -> Result<QueryResult, QueryError> {
    let query = ourios_querier::dsl::parse(dsl).expect("parse DSL");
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

/// RFC 0065 B17: a group whose tail cannot be read leaves the query its
/// Parquet results, and the response names the group, so the missing
/// records never read as "nothing happened".
#[tokio::test]
async fn an_unreadable_tail_is_reported_beside_the_parquet_results() {
    let bucket = tempfile::TempDir::new().expect("temp");
    let store = Store::local(bucket.path()).expect("store");
    publish(&store, &records("a", 0..3));
    let tail = FakeTail {
        unavailable: true,
        ..FakeTail::default()
    };
    let querier = Querier::new(bucket.path()).with_tail(Arc::new(tail));

    let result = run(&querier, "true | count", None).await.expect("query");

    assert_eq!(result.aggregate.expect("count")[0].count, 3);
    assert_eq!(result.tail_unavailable, [GROUP]);
}

/// RFC 0065 B17: a cut still below the tail after the bounded restarts is
/// reported the same way.
#[tokio::test]
async fn a_cut_too_old_past_the_restarts_is_reported() {
    let bucket = tempfile::TempDir::new().expect("temp");
    let store = Store::local(bucket.path()).expect("store");
    publish(&store, &records("a", 0..3));
    let tail = FakeTail {
        too_old: AtomicUsize::new(usize::MAX),
        ..FakeTail::default()
    };
    let querier = Querier::new(bucket.path()).with_tail(Arc::new(tail));

    let result = run(&querier, "true | count", None).await.expect("query");

    assert_eq!(result.aggregate.expect("count")[0].count, 3);
    assert_eq!(result.tail_unavailable, [GROUP]);
}

/// RFC 0065 B17: with `require_complete` an unreadable tail fails the query,
/// naming the group, and returns no rows.
#[tokio::test]
async fn require_complete_fails_an_unreadable_tail() {
    let bucket = tempfile::TempDir::new().expect("temp");
    let store = Store::local(bucket.path()).expect("store");
    publish(&store, &records("a", 0..3));
    let tail = FakeTail {
        unavailable: true,
        ..FakeTail::default()
    };
    let querier = Querier::new(bucket.path()).with_tail(Arc::new(tail));

    let error = run_with(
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
                if tail_unavailable == &[GROUP] && parquet_unavailable.is_empty()
        ),
        "{error:?}"
    );
}

/// A complete result is unchanged by `require_complete`, and names nothing.
#[tokio::test]
async fn require_complete_answers_a_complete_query() {
    let bucket = tempfile::TempDir::new().expect("temp");
    let querier =
        Querier::new(bucket.path()).with_tail(Arc::new(FakeTail::with_rows(records("a", 0..3))));

    let result = run_with(
        &querier,
        "true | count",
        QueryOptions::default().with_require_complete(),
    )
    .await
    .expect("complete");

    assert_eq!(result.aggregate.expect("count")[0].count, 3);
    assert!(result.tail_unavailable.is_empty());
}

/// Cuts that cannot be read leave unknown which groups' tails go unread,
/// so the query fails, naming the group, rather than answer as if the
/// rest were complete.
#[tokio::test]
async fn cuts_that_cannot_be_read_fail_the_query() {
    let bucket = tempfile::TempDir::new().expect("temp");
    let store = Store::local(bucket.path()).expect("store");
    publish(&store, &records("a", 0..3));
    let tail = FakeTail {
        cuts_unavailable: Some(2),
        ..FakeTail::default()
    };
    let querier = Querier::new(bucket.path()).with_tail(Arc::new(tail));

    let error = run(&querier, "true | count", None)
        .await
        .expect_err("fails");

    assert!(
        matches!(error, QueryError::TailUnavailable { group: 2 }),
        "{error:?}"
    );
}

/// RFC 0065 §6.7 with B17: a file published after the query compiled,
/// its template audited first, still matches `body ==` when the tail read
/// then fails: the scan falls back to Parquet with the map acquired after
/// the listing, as a read tail would have.
#[tokio::test]
async fn body_equality_matches_a_new_file_when_the_tail_read_fails() {
    use ourios_core::audit::{AuditEvent, AuditPayload, TemplateChange, hash_triggering_line};

    let bucket = tempfile::TempDir::new().expect("temp");
    let created = AuditEvent {
        tenant_id: TenantId::new("a"),
        timestamp: crate::common::at(TS0),
        payload: AuditPayload::Template {
            template_id: 8,
            triggering_line_hash: hash_triggering_line(LOGGED_IN.as_bytes()),
            triggering_line_sample: None,
            change: TemplateChange::Created {
                new_template: LOGGED_IN.to_owned(),
            },
        },
    };
    let tail = FakeTail {
        at_cuts: Some((
            bucket.path().to_path_buf(),
            vec![created],
            vec![logged_in(8, 5, "4711", "10.0.0.3")],
        )),
        unavailable: true,
        ..FakeTail::default()
    };
    let querier = Querier::new(bucket.path()).with_tail(Arc::new(tail));

    let result = run(
        &querier,
        r#"body == "user 4711 logged in from 10.0.0.3" | limit 10"#,
        None,
    )
    .await
    .expect("query");

    assert_eq!(seqs(&result), [5]);
    assert_eq!(result.tail_unavailable, [GROUP]);
}
