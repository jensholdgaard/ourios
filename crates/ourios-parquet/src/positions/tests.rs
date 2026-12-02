use ourios_core::record::{IngestPosition, MinedRecord};

use super::{FilePositions, Span, object_positions};
use crate::PromotedAttributes;
use crate::store::Store;
use crate::test_records::{TS0, partition, rec};
use crate::writer::{DEFAULT_ZSTD_LEVEL, Writer};

fn at(group: u32, seq: u64) -> MinedRecord {
    MinedRecord {
        ingest_position: Some(IngestPosition {
            group,
            seq,
            index: 0,
        }),
        ..rec(1, TS0 + seq)
    }
}

/// Write `recs` as one file, with the position columns or without; its key.
fn write(store: &Store, recs: &[MinedRecord], positioned: bool) -> String {
    let mut writer = if positioned {
        Writer::open_in_with_ingest_positions(
            store,
            partition(),
            DEFAULT_ZSTD_LEVEL,
            PromotedAttributes::default(),
        )
    } else {
        Writer::open_in(store, partition())
    }
    .expect("open writer");
    writer.append_records(recs).expect("append");
    writer.close().expect("close").key
}

fn span(groups: std::ops::RangeInclusive<u32>, seqs: std::ops::RangeInclusive<u64>) -> Span {
    Span { groups, seqs }
}

/// RFC 0065 §6.7 step 4: a flushed file's footer bounds its positions,
/// one span per row group, without reading a row.
#[tokio::test]
async fn a_files_footer_bounds_its_positions() {
    let store = Store::in_memory();
    let key = write(&store, &[at(3, 10), at(3, 14), at(3, 12)], true);

    let positions = object_positions(&store, &key).await.expect("positions");

    assert_eq!(positions, FilePositions::Spans(vec![span(3..=3, 10..=14)]));
}

/// A file without the position columns has no positions, so it never goes
/// through position dedup.
#[tokio::test]
async fn a_file_without_positions_has_none() {
    let store = Store::in_memory();
    let key = write(&store, &[rec(1, TS0)], false);

    let positions = object_positions(&store, &key).await.expect("positions");

    assert_eq!(positions, FilePositions::None);
}

/// Two files overlap only where a group and a sequence range both meet;
/// a file without positions overlaps nothing, and one whose positions are
/// unknown overlaps every positioned file.
#[test]
fn files_overlap_where_a_group_and_a_sequence_range_meet() {
    let file = FilePositions::Spans(vec![span(3..=3, 10..=14)]);
    let cases = [
        (FilePositions::Spans(vec![span(3..=3, 14..=20)]), true),
        (FilePositions::Spans(vec![span(3..=3, 15..=20)]), false),
        (FilePositions::Spans(vec![span(4..=4, 10..=14)]), false),
        (FilePositions::Spans(vec![span(1..=5, 0..=10)]), true),
        (FilePositions::None, false),
        (FilePositions::Unknown, true),
    ];
    for (other, overlaps) in cases {
        assert_eq!(file.overlaps(&other), overlaps, "{other:?}");
        assert_eq!(other.overlaps(&file), overlaps, "{other:?}, reversed");
    }
    assert!(!FilePositions::None.overlaps(&FilePositions::Unknown));
}

/// A file of only the two position columns, `rows` in order, written with
/// `props`: the footer shapes the writers can produce, and some they do not.
fn footer_file(
    store: &Store,
    key: &str,
    rows: &[Option<(u32, u64)>],
    props: parquet::file::properties::WriterProperties,
) {
    use std::sync::Arc;

    use arrow_array::{ArrayRef, RecordBatch, UInt32Array, UInt64Array};
    use arrow_schema::{DataType, Field, Schema};

    let schema = Arc::new(Schema::new(vec![
        Field::new(crate::columns::INGEST_GROUP, DataType::UInt32, true),
        Field::new(crate::columns::INGEST_SEQ, DataType::UInt64, true),
    ]));
    let groups: UInt32Array = rows.iter().map(|row| row.map(|(group, _)| group)).collect();
    let seqs: UInt64Array = rows.iter().map(|row| row.map(|(_, seq)| seq)).collect();
    let columns: Vec<ArrayRef> = vec![Arc::new(groups), Arc::new(seqs)];
    let batch = RecordBatch::try_new(Arc::clone(&schema), columns).expect("batch");
    let mut bytes = Vec::new();
    let mut writer =
        parquet::arrow::ArrowWriter::try_new(&mut bytes, schema, Some(props)).expect("writer");
    writer.write(&batch).expect("write");
    writer.close().expect("close");
    store.put_blocking(key, bytes).expect("put");
}

fn row_groups_of(rows: usize) -> parquet::file::properties::WriterProperties {
    parquet::file::properties::WriterProperties::builder()
        .set_max_row_group_row_count(Some(rows))
        .build()
}

fn positions_of(store: &Store, key: &str) -> FilePositions {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
        .block_on(object_positions(store, key))
        .expect("positions")
}

/// Whether some span holds `(group, seq)`.
fn covers(positions: &FilePositions, (group, seq): (u32, u64)) -> bool {
    let FilePositions::Spans(spans) = positions else {
        return matches!(positions, FilePositions::Unknown);
    };
    spans
        .iter()
        .any(|span| span.groups.contains(&group) && span.seqs.contains(&seq))
}

proptest::proptest! {
    /// Every written position lies in a span of its file, whichever row
    /// group holds it, so a file sharing any one position with it, the
    /// last row group's included, overlaps it.
    #[test]
    fn every_written_position_is_covered_and_overlaps(
        rows in proptest::collection::vec((0_u32..4, 0_u64..1_000), 1..60),
        row_group in 1_usize..8,
        shared in proptest::prelude::any::<proptest::sample::Index>(),
    ) {
        let store = Store::in_memory();
        let written: Vec<_> = rows.iter().copied().map(Some).collect();
        footer_file(&store, "file", &written, row_groups_of(row_group));
        let positions = positions_of(&store, "file");

        for &row in &rows {
            proptest::prop_assert!(covers(&positions, row), "{row:?} in {positions:?}");
        }
        let one = rows[shared.index(rows.len())];
        footer_file(&store, "other", &[Some(one)], row_groups_of(1));
        let other = positions_of(&store, "other");
        proptest::prop_assert!(positions.overlaps(&other), "{one:?}: {positions:?}");
    }
}

/// A footer without statistics for the position columns cannot bound
/// them: `Unknown`, which meets every positioned file, never `None`.
#[test]
fn missing_statistics_are_unknown_not_empty() {
    use parquet::file::properties::{EnabledStatistics, WriterProperties};

    let store = Store::in_memory();
    let props = WriterProperties::builder()
        .set_statistics_enabled(EnabledStatistics::None)
        .build();
    footer_file(&store, "file", &[Some((1, 5))], props);

    assert_eq!(positions_of(&store, "file"), FilePositions::Unknown);
}

/// Rows without a position are never deduplicated: a row group of them
/// alone adds no span, and beside positioned rows the span bounds only
/// the positioned ones.
#[test]
fn null_positions_add_no_span() {
    let store = Store::in_memory();
    footer_file(&store, "nulls", &[None, None], row_groups_of(8));
    footer_file(
        &store,
        "mixed",
        &[None, Some((2, 7)), None, None, Some((2, 9))],
        row_groups_of(2),
    );

    assert_eq!(positions_of(&store, "nulls"), FilePositions::None);
    assert_eq!(
        positions_of(&store, "mixed"),
        FilePositions::Spans(vec![span(2..=2, 7..=7), span(2..=2, 9..=9)])
    );
}

/// A query engine reads the same positions through the raw object store
/// it holds, at the file's full location.
#[tokio::test]
async fn a_raw_object_store_reads_the_same_positions() {
    let store = Store::in_memory();
    let key = write(&store, &[at(5, 1), at(5, 3)], true);

    let raw = store.object_store();
    let located =
        super::located_positions(raw.as_ref(), &object_store::path::Path::from(key.as_str()))
            .await
            .expect("positions");

    assert_eq!(located, FilePositions::Spans(vec![span(5..=5, 1..=3)]));
}
