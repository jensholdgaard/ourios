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
