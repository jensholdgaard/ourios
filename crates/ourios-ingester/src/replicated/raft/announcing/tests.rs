use ourios_core::record::{BodyKind, IngestPosition, MinedRecord};
use ourios_core::tenant::TenantId;
use ourios_wal::{Control, PublishedRun};

use super::super::proposer::Delivered;
use super::{MAX_RUNS, Step, after, chunked, entries, runs_of, uncovered};

fn at(position: Option<(u32, u64, u32)>) -> MinedRecord {
    MinedRecord {
        tenant_id: TenantId::new("acme"),
        template_id: 1,
        template_version: 1,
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
        body_kind: BodyKind::String,
        params: Vec::new(),
        separators: Vec::new(),
        body: Some("line".to_owned()),
        confidence: 0.0,
        lossy_flag: true,
        ingest_position: position.map(|(group, seq, index)| IngestPosition { group, seq, index }),
    }
}

fn run(seq: u64, first_index: u32, count: u32) -> PublishedRun {
    PublishedRun {
        seq,
        first_index,
        count,
    }
}

/// Positions out of order, repeated (a replayed row), split across two
/// batches with a gap, of another log, or absent give ascending runs of
/// this log's positions, each repeat counted once.
#[test]
fn a_files_positions_become_ascending_runs() {
    let records: Vec<MinedRecord> = [
        Some((7, 9, 1)),
        Some((7, 5, 2)),
        Some((7, 5, 0)),
        Some((7, 5, 1)),
        Some((7, 5, 1)),
        Some((8, 5, 3)),
        None,
        Some((7, 5, 4)),
        Some((7, 9, 0)),
    ]
    .into_iter()
    .map(at)
    .collect();

    assert_eq!(
        runs_of(7, &records),
        [run(5, 0, 3), run(5, 4, 1), run(9, 0, 2)]
    );
    assert!(runs_of(7, &[at(None)]).is_empty());
}

/// Runs past what one entry carries split into entries naming the same
/// key, in order; none without runs.
#[test]
fn runs_split_into_entries_that_each_fit() {
    let runs: Vec<_> = (0..5).map(|n| run(1, n * 2, 1)).collect();

    let split = chunked([3; 16], "k", &runs, 2);

    let carried: Vec<_> = split.iter().map(|entry| entry.runs.clone()).collect();
    assert_eq!(
        carried,
        [runs[..2].to_vec(), runs[2..4].to_vec(), runs[4..].to_vec()]
    );
    assert!(
        split
            .iter()
            .all(|entry| entry.key == "k" && entry.proposer == [3; 16])
    );
    assert!(chunked([3; 16], "k", &[], 2).is_empty());
}

/// At the real limit with the longest key, every entry's frame fits.
#[test]
fn the_most_runs_an_entry_carries_fit_a_frame() {
    let key = "k".repeat(ourios_wal::MAX_KEY_LEN);
    let runs: Vec<_> = (0..=u32::try_from(MAX_RUNS).expect("fits"))
        .map(|n| run(1, n * 2, 1))
        .collect();

    let split = entries([3; 16], &key, &runs);

    assert_eq!(split.len(), 2);
    for entry in split {
        let bytes = Control::Published(entry).to_bytes();
        assert!(bytes.len() <= Control::MAX_BYTES, "{}", bytes.len());
    }
}

/// RFC 0065 §6.8: a held kind, no leader, a run the leader's newer cut
/// passed, or another flusher in the leader's log (an assignment a later
/// leader may drop) is tried again; acceptance, or an answer a retry
/// cannot mend, ends it. The loop ends too once the applied assignment
/// names another replica.
#[test]
fn every_answer_but_acceptance_or_a_defect_is_tried_again() {
    for again in [
        None,
        Some(Delivered::KindUnsupported),
        Some(Delivered::Undelivered("no leader".to_owned())),
        Some(Delivered::Stale(
            "a run at or below the leader's cut".to_owned(),
        )),
        Some(Delivered::NotFlusher {
            leader: "n".to_owned(),
        }),
    ] {
        assert_eq!(after(again.as_ref()), Step::Again, "{again:?}");
    }
    for done in [
        Delivered::Accepted { appended: None },
        Delivered::Malformed("skew".to_owned()),
    ] {
        assert_eq!(after(Some(&done)), Step::Done, "{done:?}");
    }
}

/// An entry is proposed with only the runs above the applied cut: a run a
/// checkpoint passed is in the store, and the leader would refuse the
/// whole entry as stale for it. With none left, nothing is proposed.
#[test]
fn runs_a_checkpoint_passed_are_left_out() {
    let entry = ourios_wal::Published {
        proposer: [3; 16],
        key: "k".to_owned(),
        runs: vec![run(9, 0, 2), run(10, 0, 1), run(11, 4, 3)],
    };

    let left = uncovered(&entry, Some(10)).expect("a run above the cut");
    assert_eq!(left.runs, [run(11, 4, 3)]);
    assert_eq!((left.key.as_str(), left.proposer), ("k", [3; 16]));
    assert_eq!(uncovered(&entry, None), Some(entry.clone()));
    assert_eq!(uncovered(&entry, Some(11)), None);
}
