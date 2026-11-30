use ourios_parquet::positions::{FilePositions, Span};
use proptest::prelude::*;

use super::select;

fn spans(spans: &[(u32, u32, u64, u64)]) -> FilePositions {
    FilePositions::Spans(
        spans
            .iter()
            .map(|&(g0, g1, s0, s1)| Span {
                groups: g0..=g1,
                seqs: s0..=s1,
            })
            .collect(),
    )
}

/// The oracle: an input needs dedup when its positions meet any other
/// input's, the tail's included.
fn pairwise(files: &[FilePositions], tail: &FilePositions) -> Vec<bool> {
    (0..files.len())
        .map(|i| {
            files[i].overlaps(tail)
                || (0..files.len()).any(|j| j != i && files[i].overlaps(&files[j]))
        })
        .collect()
}

/// RFC 0065 §6.7 step 4: only files whose positions meet another input's
/// go through dedup; one ascending run per file in steady state leaves
/// only the newest file, beside the tail, in it.
#[test]
fn only_files_meeting_another_input_need_dedup() {
    let files = [
        spans(&[(0, 0, 0, 99)]),
        spans(&[(0, 0, 100, 199)]),
        spans(&[(0, 0, 200, 299)]),
        spans(&[(1, 1, 0, 50)]),
        FilePositions::None,
    ];
    let tail = spans(&[(0, 0, 250, 400)]);

    assert_eq!(select(&files, &tail), [false, false, true, false, false]);
}

/// Two live files holding one position (a flusher reassignment, a replay)
/// both go through dedup, tail or not.
#[test]
fn two_files_sharing_positions_both_need_dedup() {
    let files = [
        spans(&[(2, 2, 0, 10)]),
        spans(&[(2, 2, 10, 20)]),
        spans(&[(2, 2, 21, 30)]),
    ];

    assert_eq!(select(&files, &FilePositions::None), [true, true, false]);
}

/// A file whose positions are unknown meets every positioned input, so it
/// and they all go through dedup; files without positions never do.
#[test]
fn unknown_positions_send_every_positioned_input_to_dedup() {
    let files = [
        FilePositions::Unknown,
        spans(&[(0, 0, 0, 1)]),
        FilePositions::None,
    ];

    assert_eq!(select(&files, &FilePositions::None), [true, true, false]);
}

fn positions() -> impl Strategy<Value = FilePositions> {
    let span = (0_u32..3, 0_u32..2, 0_u64..60, 0_u64..15)
        .prop_map(|(g, wide, s, len)| (g, g + wide, s, s + len));
    prop_oneof![
        1 => Just(FilePositions::None),
        1 => Just(FilePositions::Unknown),
        8 => proptest::collection::vec(span, 1..4).prop_map(|s| spans(&s)),
    ]
}

proptest! {
    /// The sweep marks exactly the inputs the pairwise oracle does.
    #[test]
    fn the_sweep_agrees_with_every_pair(
        files in proptest::collection::vec(positions(), 0..12),
        tail in positions(),
    ) {
        prop_assert_eq!(select(&files, &tail), pairwise(&files, &tail));
    }
}

/// A span across more groups than the sweep splits is compared pair by
/// pair, with the same answer.
#[test]
fn a_span_across_many_groups_is_compared_pairwise() {
    let files = [
        spans(&[(0, 1_000, 40, 50)]),
        spans(&[(700, 700, 45, 46)]),
        spans(&[(700, 700, 51, 60)]),
    ];

    assert_eq!(select(&files, &FilePositions::None), [true, true, false]);
    assert_eq!(
        select(&files, &FilePositions::None),
        pairwise(&files, &FilePositions::None)
    );
}

/// A file of only the position columns holding `rows`, at `path`; its URL.
fn positioned_file(
    path: &std::path::Path,
    rows: &[(u32, u64)],
) -> datafusion::datasource::listing::ListingTableUrl {
    use std::sync::Arc;

    use datafusion::arrow::array::{ArrayRef, RecordBatch, UInt32Array, UInt64Array};
    use datafusion::arrow::datatypes::{DataType, Field, Schema};

    let schema = Arc::new(Schema::new(vec![
        Field::new(
            ourios_parquet::columns::INGEST_GROUP,
            DataType::UInt32,
            true,
        ),
        Field::new(ourios_parquet::columns::INGEST_SEQ, DataType::UInt64, true),
    ]));
    let groups: UInt32Array = rows.iter().map(|&(group, _)| Some(group)).collect();
    let seqs: UInt64Array = rows.iter().map(|&(_, seq)| Some(seq)).collect();
    let columns: Vec<ArrayRef> = vec![Arc::new(groups), Arc::new(seqs)];
    let batch = RecordBatch::try_new(Arc::clone(&schema), columns).expect("batch");
    let file = std::fs::File::create(path).expect("create");
    let mut writer = parquet::arrow::ArrowWriter::try_new(file, schema, None).expect("writer");
    writer.write(&batch).expect("write");
    writer.close().expect("close");
    datafusion::datasource::listing::ListingTableUrl::parse(path.display().to_string())
        .expect("url")
}

/// The tail's rows as one batch of position columns.
fn tail_rows(rows: &[(u32, u64)]) -> Vec<datafusion::arrow::array::RecordBatch> {
    use std::sync::Arc;

    use datafusion::arrow::array::{ArrayRef, RecordBatch, UInt32Array, UInt64Array};

    let groups: UInt32Array = rows.iter().map(|&(group, _)| Some(group)).collect();
    let seqs: UInt64Array = rows.iter().map(|&(_, seq)| Some(seq)).collect();
    let columns: Vec<(&str, ArrayRef)> = vec![
        (ourios_parquet::columns::INGEST_GROUP, Arc::new(groups)),
        (ourios_parquet::columns::INGEST_SEQ, Arc::new(seqs)),
    ];
    vec![RecordBatch::try_from_iter(columns).expect("batch")]
}

/// RFC 0065 §6.7 step 4 over real footers: the files whose positions meet
/// another file's or the tail's go through dedup, the rest are scanned as
/// they are, and no file is lost or listed twice.
#[tokio::test]
async fn the_listing_splits_by_what_its_footers_say() {
    let dir = tempfile::tempdir().expect("tmp");
    let a = positioned_file(&dir.path().join("a.parquet"), &[(0, 0), (0, 4)]);
    let b = positioned_file(&dir.path().join("b.parquet"), &[(0, 3), (0, 8)]);
    let c = positioned_file(&dir.path().join("c.parquet"), &[(0, 20), (0, 25)]);
    let ctx = crate::exec::session();
    let urls = vec![a.clone(), b.clone(), c.clone()];

    let without_tail = super::split(&ctx, urls.clone(), &[]).await;
    let with_tail = super::split(&ctx, urls, &tail_rows(&[(0, 24), (0, 30)])).await;

    assert_eq!(without_tail.deduplicated, [a.clone(), b.clone()]);
    assert_eq!(without_tail.plain, std::slice::from_ref(&c));
    assert_eq!(with_tail.deduplicated, [a, b, c]);
    assert!(with_tail.plain.is_empty());
}

/// One file and no tail meets nothing: it is scanned as it is, without a
/// second footer read.
#[tokio::test]
async fn one_file_without_a_tail_is_scanned_as_it_is() {
    let dir = tempfile::tempdir().expect("tmp");
    let missing = datafusion::datasource::listing::ListingTableUrl::parse(
        dir.path().join("absent.parquet").display().to_string(),
    )
    .expect("url");

    let split = super::split(&crate::exec::session(), vec![missing.clone()], &[]).await;

    assert_eq!(split.plain, [missing]);
    assert!(split.deduplicated.is_empty());
}
