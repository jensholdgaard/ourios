//! RFC0052.7 — The WAL's state is exported.
//! See `docs/rfcs/0052-wal-reclamation-and-quiesce-recovery.md` §5.
//!
//! Its own test binary, like `perf_metrics.rs` (RFC0028.2 exempt list
//! in `README.md`): it installs the **global** in-memory meter provider
//! and a global `tracing` subscriber bridged onto an in-memory log
//! exporter, and two global-installing tests in one binary would race.
//! The legs here share both installs, so they run one at a time.
//!
//! One binary, six legs, one module each: `instruments` (the exported
//! stream), `transitions` (each edge's event), `live_check` (every
//! RFC 0052 event against the registry) and `snapshot_discard` (#884:
//! startup recovery emits `ourios.receiver.snapshot.discarded` once per
//! discarded tenant with its `error.type`, none for a restored one, and
//! live-checks the event, so CI's weaver rerun of this binary covers it
//! too), and `hold_started` (RFC0056.11: a held tenant's
//! `ourios.receiver.tenant.hold.started`, live-checked the same way), and
//! `observer_error` (a failing stored-file observer is named once per
//! file, live-checked the same way); `harness`, `metric_read` and
//! `drivers` are what they share.

#[path = "../it/ingest_support/mod.rs"]
mod ingest_support;
#[path = "../it/rfc0052_barrier_support.rs"]
mod rfc0052_barrier_support;

mod drivers;
mod harness;
mod hold_started;
mod instruments;
mod live_check;
mod metric_read;
mod observer_error;
mod snapshot_discard;
mod transitions;
