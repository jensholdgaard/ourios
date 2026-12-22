//! A page of kept rows, and the template definitions a tail replica sends
//! with it (RFC 0065 §6.7).

use std::collections::{BTreeMap, BTreeSet};

use ourios_core::audit::{AuditEvent, AuditPayload, TemplateChange};
use ourios_core::tenant::TenantId;
use ourios_parquet::partition::effective_time_unix_nano;

use super::super::super::mining::tests::{events_of, miner_of};
use super::super::super::mining::{GroupMiner, Mined, MinedRow};
use super::super::super::types::GroupEntry;
use super::super::tests::entries;
use super::super::{Bounds, Kept};
use super::{Definitions, RowPage, RowScan, TemplateKey};
use crate::record_sink::estimate_bytes;

const UNBOUNDED: Bounds = Bounds {
    audit: usize::MAX,
    rows: usize::MAX,
};

/// What a tail replica keeps of `entries` above `cut`, its miner after
/// mining them, and everything they mined.
fn mined(entries: &[GroupEntry], cut: u64) -> (Kept, GroupMiner, Vec<(u64, Mined)>) {
    let mut miner = miner_of(entries);
    let mut kept = Kept::new(UNBOUNDED);
    let mut log = Vec::new();
    for applied in events_of(entries, 64) {
        let index = applied.at.index;
        let out = miner.apply(applied).expect("mined");
        kept.keep(index, out.clone());
        log.push((index, out));
    }
    kept.checkpoint(cut);
    (kept, miner, log)
}

fn acme() -> TenantId {
    TenantId::new("acme")
}

fn scan(tenant: &TenantId, from: u64, read: u64) -> RowScan<'_> {
    RowScan {
        tenant,
        from,
        read,
        range: None,
        after: None,
    }
}

/// Every row `scan` should select from `log`, in log order.
fn selected(log: &[(u64, Mined)], scan: &RowScan<'_>) -> Vec<MinedRow> {
    log.iter()
        .flat_map(|(_, mined)| mined.rows.iter().cloned())
        .filter(|row| {
            let at = row.position.seq;
            let time = effective_time_unix_nano(&row.record).ok();
            let in_range = scan.range.is_none_or(|(start, end)| {
                time.and_then(|t| u64::try_from(t).ok())
                    .is_some_and(|t| start <= t && t < end)
            });
            &row.record.tenant_id == scan.tenant && at > scan.from && at <= scan.read && in_range
        })
        .collect()
}

#[test]
fn a_page_holds_one_tenants_rows_above_from_through_the_read_point() {
    let (kept, _, log) = mined(&entries(10), 0);
    let tenant = acme();
    let scan = scan(&tenant, 4, 9);
    let expected = selected(&log, &scan);
    assert!(!expected.is_empty());
    assert!(
        expected.len() < selected(&log, &self::scan(&tenant, 0, u64::MAX)).len(),
        "from and read exclude rows"
    );
    assert_eq!(
        kept.page(&scan, usize::MAX),
        RowPage {
            rows: expected,
            next: None
        }
    );
}

/// Pages within a budget read the scan once, in order: each ends where
/// the next starts after, and none passes the budget unless it holds a
/// single row.
#[test]
fn pages_resume_after_their_last_position_and_read_the_scan_once() {
    let (kept, _, log) = mined(&entries(10), 0);
    let tenant = acme();
    let whole = selected(&log, &scan(&tenant, 0, u64::MAX));
    let budget = whole
        .iter()
        .take(3)
        .map(|row| estimate_bytes(&row.record))
        .sum();
    let mut read = Vec::new();
    let mut after = None;
    let mut pages = 0;
    loop {
        let page = kept.page(
            &RowScan {
                after,
                ..scan(&tenant, 0, u64::MAX)
            },
            budget,
        );
        let bytes: usize = page
            .rows
            .iter()
            .map(|row| estimate_bytes(&row.record))
            .sum();
        assert!(
            bytes <= budget || page.rows.len() == 1,
            "{bytes} > {budget}"
        );
        assert!(!page.rows.is_empty());
        pages += 1;
        let last = page
            .rows
            .last()
            .map(|row| (row.position.seq, row.position.index));
        read.extend(page.rows);
        match page.next {
            Some(next) => {
                assert_eq!(Some(next), last);
                after = Some(next);
            }
            None => break,
        }
    }
    assert!(pages > 2, "{pages} pages");
    assert_eq!(read, whole);
}

/// `log` with each row's time distinct: its position, in microseconds.
fn timed(log: &[(u64, Mined)]) -> Vec<(u64, Mined)> {
    log.iter()
        .map(|(index, mined)| {
            let mut mined = mined.clone();
            for row in &mut mined.rows {
                row.record.time_unix_nano =
                    row.position.seq * 1_000_000 + u64::from(row.position.index);
            }
            (*index, mined)
        })
        .collect()
}

#[test]
fn a_range_selects_rows_by_their_effective_time() {
    let (_, _, log) = mined(&entries(10), 0);
    let log = timed(&log);
    let mut kept = Kept::new(UNBOUNDED);
    for (index, mined) in &log {
        kept.keep(*index, mined.clone());
    }
    let tenant = acme();
    let times: BTreeSet<u64> = selected(&log, &scan(&tenant, 0, u64::MAX))
        .iter()
        .filter_map(|row| effective_time_unix_nano(&row.record).ok())
        .filter_map(|t| u64::try_from(t).ok())
        .collect();
    let (&start, &end) = (
        times.iter().nth(1).expect("times"),
        times.iter().nth_back(1).expect("times"),
    );
    let ranged = RowScan {
        range: Some((start, end)),
        ..scan(&tenant, 0, u64::MAX)
    };
    let expected = selected(&log, &ranged);
    assert!(!expected.is_empty());
    assert_eq!(kept.page(&ranged, usize::MAX).rows, expected);
}

/// The definitions the audit stream records: what the querier's registry
/// folds from it.
fn recorded(log: &[(u64, Mined)], tenant: &TenantId) -> Definitions {
    let mut held = BTreeMap::new();
    for event in log.iter().flat_map(|(_, mined)| &mined.audit) {
        for (key, template) in bound(event, tenant) {
            held.insert(key, template);
        }
    }
    held
}

fn bound(event: &AuditEvent, tenant: &TenantId) -> Vec<(TemplateKey, String)> {
    let AuditPayload::Template {
        template_id: id,
        change,
        ..
    } = &event.payload
    else {
        return Vec::new();
    };
    if &event.tenant_id != tenant {
        return Vec::new();
    }
    match change {
        TemplateChange::Created { new_template } => vec![((*id, 1), new_template.clone())],
        TemplateChange::Widened {
            new_version,
            new_template,
            ..
        }
        | TemplateChange::TypeExpanded {
            new_version,
            new_template,
            ..
        } => vec![((*id, *new_version), new_template.clone())],
        TemplateChange::Adopted {
            template_version,
            new_template,
        } => vec![((*id, *template_version), new_template.clone())],
        TemplateChange::RejectedDegenerate { .. } => Vec::new(),
    }
}

/// RFC 0065 §6.7: whatever cut a replica has applied, what it keeps and
/// what its miner holds define every template version its kept rows use,
/// exactly as the audit stream records them, without the store.
#[test]
fn kept_and_mined_definitions_cover_every_kept_row_as_recorded() {
    let entries = entries(40);
    let tenant = acme();
    let mut from_kept = 0;
    for cut in [0, 4, 9, 15] {
        let (kept, miner, log) = mined(&entries, cut);
        let wanted: BTreeSet<TemplateKey> = kept
            .rows()
            .filter(|row| row.record.tenant_id == tenant)
            .map(|row| (row.record.template_id, row.record.template_version))
            .collect();
        assert!(!wanted.is_empty(), "cut {cut}");
        let mut got = miner.definitions(&tenant, &wanted);
        let older = kept.definitions(&tenant, &wanted);
        from_kept += older.keys().filter(|key| !got.contains_key(key)).count();
        got.extend(older);
        let recorded = recorded(&log, &tenant);
        let expected: Definitions = wanted
            .iter()
            .map(|key| (*key, recorded.get(key).cloned().expect("recorded")))
            .collect();
        assert_eq!(got, expected, "cut {cut}");
    }
    assert!(from_kept > 0, "some version only the kept events define");
}

/// RFC 0065 §6.7: once a checkpoint has dropped a template's creation
/// event, kept rows may still use its first version after the miner has
/// widened it; one lookup of the replica's state, the miner's and what it
/// keeps together, still defines that version from the widening's event.
#[test]
fn a_version_widened_after_its_creation_was_checkpointed_is_still_defined() {
    let entries = entries(40);
    let tenant = acme();
    let (_, _, log) = mined(&entries, 0);
    let recorded = recorded(&log, &tenant);
    let mut covered = 0;
    for cut in 0..=log.last().map_or(0, |(index, _)| *index) {
        let (kept, miner, _) = mined(&entries, cut);
        let wanted: BTreeSet<TemplateKey> = kept
            .rows()
            .filter(|row| row.record.tenant_id == tenant)
            .map(|row| (row.record.template_id, row.record.template_version))
            .collect();
        let replaced: BTreeSet<TemplateKey> = wanted
            .iter()
            .copied()
            .filter(|key| {
                !miner
                    .definitions(&tenant, &BTreeSet::from([*key]))
                    .contains_key(key)
            })
            .collect();
        if replaced.is_empty() {
            continue;
        }
        covered += 1;
        let defined = miner.definitions_with(&kept, &tenant, &wanted);
        for key in &wanted {
            assert_eq!(defined.get(key), recorded.get(key), "cut {cut}, {key:?}");
        }
    }
    assert!(
        covered > 0,
        "a cut where a kept row uses a replaced version"
    );
}

/// The exact runs of `rows`' positions, as a published entry names them.
fn runs_of(rows: &[MinedRow]) -> Vec<ourios_wal::PublishedRun> {
    let mut runs: Vec<ourios_wal::PublishedRun> = Vec::new();
    for row in rows {
        let (seq, index) = (row.position.seq, row.position.index);
        match runs.last_mut() {
            Some(run) if run.seq == seq && run.first_index + run.count == index => run.count += 1,
            _ => runs.push(ourios_wal::PublishedRun {
                seq,
                first_index: index,
                count: 1,
            }),
        }
    }
    runs
}

fn published(key: &str, rows: &[MinedRow]) -> ourios_wal::Published {
    ourios_wal::Published {
        proposer: [1; 16],
        key: key.to_owned(),
        runs: runs_of(rows),
    }
}

/// RFC 0065 §6.7: a published entry hides the rows it names from every
/// read at or above its own log index, and only from those: a read below
/// it, a scan continuing an earlier read point among them, still gets the
/// rows and no key.
#[test]
fn a_published_entry_hides_its_rows_from_reads_at_or_above_it() {
    let (mut kept, _, log) = mined(&entries(10), 0);
    let tenant = acme();
    let all = selected(&log, &scan(&tenant, 0, 9));
    let in_file: Vec<MinedRow> = all
        .iter()
        .filter(|r| r.position.seq <= 4)
        .cloned()
        .collect();
    assert!(!in_file.is_empty() && in_file.len() < all.len());

    kept.publish(7, &published("data/tenant_id=acme/f.parquet", &in_file));

    let after: Vec<MinedRow> = all.iter().filter(|r| r.position.seq > 4).cloned().collect();
    assert_eq!(kept.page(&scan(&tenant, 0, 9), usize::MAX).rows, after);
    assert_eq!(
        kept.published_keys(9, &tenant),
        ["data/tenant_id=acme/f.parquet"]
    );
    assert_eq!(
        kept.page(&scan(&tenant, 0, 6), usize::MAX).rows,
        selected(&log, &scan(&tenant, 0, 6))
    );
    assert!(kept.published_keys(6, &tenant).is_empty());
}

/// A checkpoint retires a published entry once its cut reaches the
/// highest `seq` the entry names, and not before.
#[test]
fn a_checkpoint_retires_a_published_entry_it_passes() {
    let (mut kept, _, log) = mined(&entries(10), 0);
    let tenant = acme();
    let in_file: Vec<MinedRow> = selected(&log, &scan(&tenant, 0, 9))
        .into_iter()
        .filter(|r| r.position.seq <= 4)
        .collect();
    let highest = in_file.iter().map(|r| r.position.seq).max().expect("rows");
    kept.publish(7, &published("data/tenant_id=acme/f.parquet", &in_file));

    kept.checkpoint(highest - 1);
    assert_eq!(
        kept.published_keys(9, &tenant),
        ["data/tenant_id=acme/f.parquet"],
        "not yet passed"
    );
    kept.checkpoint(highest);
    assert!(kept.published_keys(9, &tenant).is_empty(), "retired");
}

/// A `Tail` answer names only the asking tenant's files: groups are
/// shared, and another tenant's key, even one whose name extends this
/// tenant's, is not its to list (`AGENTS.md` §3.7).
#[test]
fn published_keys_are_the_asking_tenants_only() {
    let (mut kept, _, log) = mined(&entries(10), 0);
    let rows = selected(&log, &scan(&acme(), 0, 9));
    for (at, key) in [
        (6, "data/tenant_id=acme/year=2026/a.parquet"),
        (7, "data/tenant_id=acme2/year=2026/b.parquet"),
        (8, "data/tenant_id=globex/year=2026/c.parquet"),
    ] {
        kept.publish(at, &published(key, &rows[..1]));
    }

    assert_eq!(
        kept.published_keys(9, &acme()),
        ["data/tenant_id=acme/year=2026/a.parquet"]
    );
    assert_eq!(
        kept.published_keys(9, &TenantId::new("globex")),
        ["data/tenant_id=globex/year=2026/c.parquet"]
    );
}

/// A published entry replayed after a restore whose cut is at or above
/// every `seq` it names hides nothing and names no key: its rows are below
/// the cut, read from the store, and the checkpoint that would have
/// retired it is already behind the restore.
#[test]
fn a_published_entry_below_the_cut_is_ignored() {
    let (mut kept, _, log) = mined(&entries(10), 0);
    let tenant = acme();
    let rows: Vec<MinedRow> = selected(&log, &scan(&tenant, 0, 9))
        .into_iter()
        .filter(|r| r.position.seq <= 4)
        .collect();
    assert!(
        !rows.is_empty(),
        "the fixture has a batch at or below the cut"
    );
    kept.checkpoint(4);

    kept.publish(5, &published("data/tenant_id=acme/f.parquet", &rows));

    assert!(kept.published_keys(9, &tenant).is_empty());
}

/// `entries` kept with each row's `gen_ai.conversation.id` log attribute
/// and `conversation.id` resource attribute set: `c-1` at even record
/// indexes, `c-2` at odd ones, so every tenant's batches hold both; and
/// every `acme` row, so tagged, in log order.
fn conversations(entries: &[GroupEntry]) -> (Kept, Vec<MinedRow>) {
    use ourios_core::otlp::any_value::Value;
    use ourios_core::otlp::{AnyValue, KeyValue};
    let (_, _, log) = mined(entries, 0);
    let mut kept = Kept::new(UNBOUNDED);
    let mut acme_rows = Vec::new();
    for (index, mut out) in log {
        for row in &mut out.rows {
            let id = if row.position.index % 2 == 0 {
                "c-1"
            } else {
                "c-2"
            };
            let tag = |key: &str| KeyValue {
                key: key.to_owned(),
                value: Some(AnyValue {
                    value: Some(Value::StringValue(id.to_owned())),
                }),
                ..KeyValue::default()
            };
            row.record.attributes.push(tag("gen_ai.conversation.id"));
            row.record.resource_attributes.push(tag("conversation.id"));
            if row.record.tenant_id == acme() {
                acme_rows.push(row.clone());
            }
        }
        kept.keep(index, out);
    }
    (kept, acme_rows)
}

fn erasure(tenant: &str, column: &str, value: &str, request: u64) -> ourios_wal::Erasure {
    ourios_wal::Erasure {
        request,
        tenant: tenant.to_owned(),
        column: column.to_owned(),
        value: value.to_owned(),
    }
}

fn conversation(row: &MinedRow) -> &str {
    ourios_parquet::promoted::project_string_value(&row.record.attributes, "gen_ai.conversation.id")
        .unwrap_or_default()
}

/// RFC 0065 §6.7: a replica that applied an erasure entry serves none of
/// the matching rows below the entry's position, to any read; rows at or
/// above it, and every other conversation, tenant or column, are served.
#[test]
fn an_erasure_hides_its_conversations_rows_below_its_position() {
    let (mut kept, rows) = conversations(&entries(10));
    let tenant = acme();
    let column = "attr.gen_ai.conversation.id";

    kept.erase(8, &erasure("acme", column, "c-1", 1));
    kept.erase(8, &erasure("globex", column, "c-2", 1));
    kept.erase(
        8,
        &erasure("acme", "resource.gen_ai.conversation.id", "c-2", 1),
    );

    let served: Vec<MinedRow> = rows
        .iter()
        .filter(|row| !(conversation(row) == "c-1" && row.position.seq < 8))
        .cloned()
        .collect();
    assert!(served.len() < rows.len(), "the erasure matches some rows");
    assert!(
        served.iter().any(|row| conversation(row) == "c-1"),
        "a c-1 row at or above the entry stays"
    );
    assert!(
        served
            .iter()
            .any(|row| conversation(row) == "c-2" && row.position.seq < 8),
        "acme's c-2 rows below the entry stay, though globex erased c-2 and a \
         resource column named it"
    );
    assert_eq!(kept.page(&scan(&tenant, 0, 12), usize::MAX).rows, served);
    let before: Vec<MinedRow> = served
        .iter()
        .filter(|row| row.position.seq <= 6)
        .cloned()
        .collect();
    assert_eq!(
        kept.page(&scan(&tenant, 0, 6), usize::MAX).rows,
        before,
        "a read whose read point predates the entry is erased too"
    );
}

/// A later entry of the same request moves its cutoff; a replayed entry
/// at or below the cut hides nothing (its rows are already in the store).
#[test]
fn a_later_entry_of_a_request_moves_its_cutoff() {
    let (mut kept, rows) = conversations(&entries(10));
    let column = "attr.gen_ai.conversation.id";
    let below = |cutoff: u64| -> Vec<MinedRow> {
        rows.iter()
            .filter(|row| !(conversation(row) == "c-1" && row.position.seq < cutoff))
            .cloned()
            .collect()
    };

    kept.erase(6, &erasure("acme", column, "c-1", 1));
    assert_eq!(kept.page(&scan(&acme(), 0, 12), usize::MAX).rows, below(6));
    kept.erase(10, &erasure("acme", column, "c-1", 1));
    assert_eq!(kept.page(&scan(&acme(), 0, 12), usize::MAX).rows, below(10));
}

/// A `resource.<key>` erasure reads the resource attributes: it hides the
/// rows whose resource value matches below its position, and keeps the
/// other value's.
#[test]
fn a_resource_column_erasure_hides_its_rows() {
    let (mut kept, rows) = conversations(&entries(10));

    kept.erase(8, &erasure("acme", "resource.conversation.id", "c-2", 1));

    let served: Vec<MinedRow> = rows
        .iter()
        .filter(|row| !(conversation(row) == "c-2" && row.position.seq < 8))
        .cloned()
        .collect();
    assert!(served.len() < rows.len(), "the erasure matches some rows");
    assert!(
        served
            .iter()
            .any(|row| conversation(row) == "c-1" && row.position.seq < 8)
    );
    assert_eq!(kept.page(&scan(&acme(), 0, 12), usize::MAX).rows, served);
}
