use ourios_wal::Erasure;

use super::Erasures;

fn erasure(at_request: u64) -> Erasure {
    Erasure {
        request: at_request,
        tenant: "acme".to_owned(),
        column: "attr.gen_ai.conversation.id".to_owned(),
        value: "c-1".to_owned(),
    }
}

/// A checkpoint retires a request once its cut reaches the cutoff, and
/// not before; requests are kept apart by `request` too.
#[test]
fn a_checkpoint_retires_the_requests_it_passes() {
    let mut erasures = Erasures::default();
    erasures.record(6, &erasure(1));
    erasures.record(9, &erasure(2));

    erasures.retire(6);
    let left: Vec<u64> = erasures
        .by_tenant
        .values()
        .flat_map(|requests| requests.values().copied())
        .collect();
    assert_eq!(left, [9]);

    erasures.retire(9);
    assert!(erasures.by_tenant.is_empty());
}
