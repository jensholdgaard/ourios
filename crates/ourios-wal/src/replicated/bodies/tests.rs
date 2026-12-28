//! The published and erasure bodies (RFC 0065 §6.5): their layout, their
//! rules, and that a build that does not read their kinds refuses them.

use super::super::{Control, KIND_ERASURE, KIND_PUBLISHED, ReplicatedRecordError};
use super::{Erasure, MAX_KEY_LEN, Published, PublishedRun};

const PROPOSER: [u8; 16] = [7; 16];

fn run(seq: u64, first_index: u32, count: u32) -> PublishedRun {
    PublishedRun {
        seq,
        first_index,
        count,
    }
}

fn published(runs: Vec<PublishedRun>) -> Published {
    Published {
        proposer: PROPOSER,
        key: "data/tenant_id=a/f.parquet".to_owned(),
        runs,
    }
}

fn erasure(column: &str, value: &str) -> Erasure {
    Erasure {
        request: 0x0102_0304_0506_0708,
        tenant: "acme".to_owned(),
        column: column.to_owned(),
        value: value.to_owned(),
    }
}

/// `control`'s bytes, read back by a build that reads every kind.
fn round_trip(control: &Control) -> Control {
    Control::read_up_to(&control.to_bytes(), KIND_ERASURE).expect("reads back")
}

fn refused(control: &Control) -> &'static str {
    match Control::read_up_to(&control.to_bytes(), KIND_ERASURE) {
        Err(ReplicatedRecordError::InvalidControlBody { why, .. }) => why,
        other => panic!("{control:?} was not refused: {other:?}"),
    }
}

#[test]
fn a_published_entry_round_trips_in_its_layout() {
    let entry = Control::Published(published(vec![run(5, 0, 3), run(5, 7, 1), run(9, 2, 4)]));

    let bytes = entry.to_bytes();

    let mut expected = vec![KIND_PUBLISHED];
    expected.extend_from_slice(&PROPOSER);
    expected.extend_from_slice(&26u16.to_le_bytes());
    expected.extend_from_slice(b"data/tenant_id=a/f.parquet");
    expected.extend_from_slice(&3u32.to_le_bytes());
    for (seq, first, count) in [(5u64, 0u32, 3u32), (5, 7, 1), (9, 2, 4)] {
        expected.extend_from_slice(&seq.to_le_bytes());
        expected.extend_from_slice(&first.to_le_bytes());
        expected.extend_from_slice(&count.to_le_bytes());
    }
    assert_eq!(bytes, expected);
    assert_eq!(round_trip(&entry), entry);
}

#[test]
fn an_erasure_entry_round_trips_in_its_layout() {
    let entry = Control::Erasure(erasure("attr.gen_ai.conversation.id", "c-1"));

    let bytes = entry.to_bytes();

    let mut expected = vec![KIND_ERASURE];
    expected.extend_from_slice(&0x0102_0304_0506_0708u64.to_le_bytes());
    expected.extend_from_slice(&4u16.to_le_bytes());
    expected.extend_from_slice(b"acme");
    expected.extend_from_slice(&27u32.to_le_bytes());
    expected.extend_from_slice(b"attr.gen_ai.conversation.id");
    expected.extend_from_slice(&3u16.to_le_bytes());
    expected.extend_from_slice(b"c-1");
    assert_eq!(bytes, expected);
    assert_eq!(round_trip(&entry), entry);
}

/// An erasure request may name the empty conversation id (RFC 0047 §3.6).
#[test]
fn an_erasure_of_the_empty_value_round_trips() {
    let entry = Control::Erasure(erasure("resource.conversation", ""));

    assert_eq!(round_trip(&entry), entry);
}

#[test]
fn a_published_entry_breaking_its_rules_is_refused() {
    let long_key = Published {
        key: "k".repeat(MAX_KEY_LEN + 1),
        ..published(vec![run(1, 0, 1)])
    };
    let cases = [
        (published(Vec::new()), "runs is not 1 to 2^32 - 1"),
        (published(vec![run(1, 0, 0)]), "a run has no records"),
        (
            published(vec![run(2, 0, 1), run(1, 0, 1)]),
            "runs are out of order or overlap",
        ),
        (
            published(vec![run(2, 0, 3), run(2, 2, 1)]),
            "runs are out of order or overlap",
        ),
        (
            published(vec![run(2, u32::MAX, 2)]),
            "a run ends past the last record index",
        ),
        (long_key, "key is not 1 to 1024 bytes"),
    ];
    for (body, why) in cases {
        let entry = Control::Published(body);
        assert_eq!(refused(&entry), why, "{entry:?}");
    }
}

#[test]
fn an_erasure_entry_breaking_its_rules_is_refused() {
    let no_tenant = Erasure {
        tenant: String::new(),
        ..erasure("attr.c", "v")
    };
    let cases = [
        (no_tenant, "tenant is not 1 to 65535 bytes"),
        (
            erasure("conversation", "v"),
            "column is not attr.<key> or resource.<key>",
        ),
    ];
    for (body, why) in cases {
        let entry = Control::Erasure(body);
        assert_eq!(refused(&entry), why, "{entry:?}");
    }
}

#[test]
fn a_truncated_or_overlong_body_is_refused() {
    let entry = Control::Erasure(erasure("attr.c", "v"));
    let bytes = entry.to_bytes();
    let mut overlong = bytes.clone();
    overlong.push(0);

    for (body, why) in [
        (&bytes[..bytes.len() - 1], "the body ends early"),
        (&overlong[..], "bytes follow the body"),
    ] {
        match Control::read_up_to(body, KIND_ERASURE) {
            Err(ReplicatedRecordError::InvalidControlBody { why: found, .. }) => {
                assert_eq!(found, why);
            }
            other => panic!("not refused: {other:?}"),
        }
    }
}

/// Until a build applies them, it reads neither kind: a replica refuses
/// the entry rather than skip it (§6.5).
#[test]
#[ignore = "superseded: the build reads the published kind, 0x05, from the slice that applies \
            it; see a_build_below_the_erasure_kind_neither_reads_nor_writes_it"]
fn a_build_below_their_kinds_reads_neither_as_known() {
    let entries = [
        Control::Published(published(vec![run(1, 0, 1)])),
        Control::Erasure(erasure("attr.c", "v")),
    ];
    for entry in entries {
        let found = entry.kind();
        assert!(found > Control::HIGHEST_KIND);
        assert!(matches!(
            Control::from_bytes(&entry.to_bytes()),
            Err(ReplicatedRecordError::UnknownControlKind { found: f }) if f == found
        ));
    }
}

/// Nor does it write them: a record this build could not read back would
/// stop its group reopening.
#[test]
#[ignore = "superseded: the build reads and writes the published kind, 0x05, from the slice \
            that applies it; see a_build_below_the_erasure_kind_neither_reads_nor_writes_it"]
fn a_build_below_their_kinds_encodes_neither() {
    use super::super::{EntryBody, RaftLogId, ReplicatedRecord};

    let entries = [
        Control::Published(published(vec![run(1, 0, 1)])),
        Control::Erasure(erasure("attr.c", "v")),
    ];
    for entry in entries {
        let found = entry.kind();
        let record = ReplicatedRecord::Entry {
            log_id: RaftLogId { term: 1, index: 1 },
            body: EntryBody::Control(entry),
        };
        assert!(matches!(
            record.encode(),
            Err(ReplicatedRecordError::UnknownControlKind { found: f }) if f == found
        ));
    }
}

/// A build that applies published entries but not erasures reads and
/// writes the one and refuses the other both ways (§6.5).
#[test]
#[ignore = "superseded: the build reads and writes the erasure kind, 0x06, from the slice that \
            applies it; see a_build_that_applies_erasures_reads_and_writes_both_kinds"]
fn a_build_below_the_erasure_kind_neither_reads_nor_writes_it() {
    use super::super::{EntryBody, RaftLogId, ReplicatedRecord};

    let record = |entry: Control| ReplicatedRecord::Entry {
        log_id: RaftLogId { term: 1, index: 1 },
        body: EntryBody::Control(entry),
    };
    let published = Control::Published(published(vec![run(1, 0, 1)]));
    assert_eq!(
        Control::from_bytes(&published.to_bytes()),
        Ok(published.clone())
    );
    assert!(record(published).encode().is_ok());

    let erasure = Control::Erasure(erasure("attr.c", "v"));
    assert!(erasure.kind() > Control::HIGHEST_KIND);
    let unknown = ReplicatedRecordError::UnknownControlKind {
        found: KIND_ERASURE,
    };
    assert_eq!(
        Control::from_bytes(&erasure.to_bytes()),
        Err(unknown.clone())
    );
    assert_eq!(record(erasure).encode(), Err(unknown));
}

/// A build that applies erasures reads and writes both variable kinds, and
/// refuses the next kind both ways (§6.5).
#[test]
fn a_build_that_applies_erasures_reads_and_writes_both_kinds() {
    use super::super::{EntryBody, RaftLogId, ReplicatedRecord};

    let record = |entry: Control| ReplicatedRecord::Entry {
        log_id: RaftLogId { term: 1, index: 1 },
        body: EntryBody::Control(entry),
    };
    for entry in [
        Control::Published(published(vec![run(1, 0, 1)])),
        Control::Erasure(erasure("attr.c", "v")),
    ] {
        assert_eq!(Control::from_bytes(&entry.to_bytes()), Ok(entry.clone()));
        assert!(record(entry).encode().is_ok());
    }
    let mut next = Control::Erasure(erasure("attr.c", "v")).to_bytes();
    next[0] = KIND_ERASURE + 1;
    assert_eq!(
        Control::from_bytes(&next),
        Err(ReplicatedRecordError::UnknownControlKind {
            found: KIND_ERASURE + 1
        })
    );
}
