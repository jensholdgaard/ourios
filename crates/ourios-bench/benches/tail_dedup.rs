//! RFC 0065 §6.7 step 4 (B19) — the cost of counting each record once by
//! ingest position.
//!
//! A replicated deployment's files carry ingest positions, and two inputs
//! can hold one record: two live files after a replay, or a file and the
//! tail. Only inputs whose positions can meet need the dedup window. The
//! corpus is `FILES` flushed files, each one ascending run of positions, as
//! a flusher writes them, so in steady state none overlaps another:
//!
//! - `tail_dedup/positioned/no_tail`: every file is scanned as it is.
//! - `tail_dedup/positioned/tail_on_newest`: a small tail overlaps only
//!   the newest file, so that file and the tail go through the window and
//!   the rest do not.
//!
//! Compare a run on the commit before the split with one after it: before,
//! every positioned row goes through the window.

use std::hint::black_box;
use std::sync::Arc;

use criterion::{Criterion, criterion_group, criterion_main};

use ourios_core::audit::ParamType;
use ourios_core::record::{BodyKind, IngestPosition, MinedRecord, Param};
use ourios_core::tenant::TenantId;
use ourios_parquet::{DEFAULT_ZSTD_LEVEL, PartitionKey, PromotedAttributes, Store, Writer};
use ourios_querier::tail::{Cuts, GroupCut, TailFuture, TailRead, TailSource};
use ourios_querier::{Querier, QueryRequest};

/// Anchored in 2026 so the derived partition path is stable.
const TS0: u64 = 1_775_127_480_000_000_000;
const FILES: u64 = 20;
const ROWS_PER_FILE: u64 = 5_000;
/// Tail rows: the newest file's last half, then as many again beyond it.
const TAIL_ROWS: u64 = ROWS_PER_FILE;
const GROUP: u32 = 0;

fn positioned(seq: u64) -> MinedRecord {
    MinedRecord {
        tenant_id: TenantId::new("a"),
        template_id: 1 + seq % 7,
        template_version: 1,
        severity_number: 9,
        severity_text: Some("INFO".to_string()),
        scope_name: Some("lib.cart".to_string()),
        scope_version: Some("1.0.0".to_string()),
        scope_attributes: Vec::new(),
        resource_schema_url: None,
        scope_schema_url: None,
        time_unix_nano: TS0 + seq,
        observed_time_unix_nano: Some(TS0 + seq + 1_000),
        attributes: Vec::new(),
        dropped_attributes_count: 0,
        resource_attributes: Vec::new(),
        trace_id: None,
        span_id: None,
        flags: 0x01,
        event_name: None,
        body_kind: BodyKind::String,
        params: vec![Param {
            type_tag: ParamType::Num,
            value: seq.to_string(),
        }],
        separators: vec![String::new(), " ".to_string()],
        body: None,
        confidence: 1.0,
        lossy_flag: false,
        ingest_position: Some(IngestPosition {
            group: GROUP,
            seq,
            index: 0,
        }),
    }
}

fn build(bucket: &std::path::Path) {
    let store = Store::local(bucket).expect("store");
    for file in 0..FILES {
        let records: Vec<_> = (file * ROWS_PER_FILE..(file + 1) * ROWS_PER_FILE)
            .map(positioned)
            .collect();
        let partition = PartitionKey::derive(&records[0]).expect("partition");
        let mut writer = Writer::open_in_with_ingest_positions(
            &store,
            partition,
            DEFAULT_ZSTD_LEVEL,
            PromotedAttributes::default(),
        )
        .expect("open writer");
        writer.append_records(&records).expect("append");
        writer.close().expect("close");
    }
}

/// A tail holding the newest file's last half and as many rows beyond it.
#[derive(Debug)]
struct Tail(Vec<u8>);

impl Tail {
    fn on_newest() -> Self {
        let start = FILES * ROWS_PER_FILE - ROWS_PER_FILE / 2;
        let rows: Vec<_> = (start..start + TAIL_ROWS).map(positioned).collect();
        Self(ourios_parquet::ipc::encode(&rows).expect("encode"))
    }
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
        Box::pin(async {
            Ok(TailRead {
                published: Vec::new(),
                pages: vec![self.0.clone()],
                templates: Vec::new(),
            })
        })
    }
}

fn everything() -> QueryRequest {
    QueryRequest {
        tenant: TenantId::new("a"),
        time_range: None,
        template_id: None,
        severity_text: None,
        limit: None,
    }
}

fn positioned_files(c: &mut Criterion) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("tokio runtime");
    let bucket = tempfile::TempDir::new().expect("temp bucket");
    build(bucket.path());
    let cases = [
        (
            "no_tail",
            Querier::new(bucket.path()),
            FILES * ROWS_PER_FILE,
        ),
        (
            "tail_on_newest",
            Querier::new(bucket.path()).with_tail(Arc::new(Tail::on_newest())),
            FILES * ROWS_PER_FILE + TAIL_ROWS / 2,
        ),
    ];

    let mut group = c.benchmark_group("tail_dedup/positioned");
    for (name, querier, expected) in &cases {
        let probe = rt.block_on(querier.run(everything())).expect("probe");
        assert_eq!(probe.rows, *expected, "{name}: each record counted once");
        group.bench_function(*name, |b| {
            b.iter(|| {
                let result = rt.block_on(querier.run(everything())).expect("query");
                black_box(result.rows)
            });
        });
    }
    group.finish();
}

criterion_group!(benches, positioned_files);
criterion_main!(benches);
