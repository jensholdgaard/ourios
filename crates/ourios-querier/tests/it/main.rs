//! The consolidated querier integration-test harness (RFC 0028 slice 2).
//!
//! One binary instead of 19: every test binary links the full `DataFusion`
//! stack, and the link count — not compilation — dominated `cargo test`
//! wall time (RFC 0028 §1 / epic #382). Files here moved verbatim from
//! `tests/*.rs`; test names gain only this harness's module-path prefix
//! (RFC0028.1). Three binaries are exempt under the RFC0028.2 rule
//! (process isolation): `tests/rfc0033_7_observability.rs` and
//! `tests/rfc0060_refresh_observability.rs` each install a process-global
//! in-memory `MeterProvider` (the RFC 0016 metrics-test shape), and
//! `tests/rfc0033_bounded_fold.rs` installs a global allocator.

mod common;

mod boundary;
mod corrupt_audit_object;
mod drift;
mod execution;
mod forward_compat;
mod manifest;
mod nan_promoted_float;
mod query_read_accounting;
mod rfc0001_otlp_fidelity;
mod rfc0001_query_semantics;
mod rfc0001_time_preserved;
mod rfc0002_21_unspecified_severity;
mod rfc0002_dsl;
mod rfc0005_13;
mod rfc0005_14_alias_derivation;
mod rfc0017_query_rows;
mod rfc0017_registry;
mod rfc0017_rendering;
mod rfc0018_otlp_compliance;
mod rfc0018_severity;
mod rfc0022_attr_columns;
mod rfc0024_properties;
mod rfc0025_rendering;
mod rfc0031_single_pass;
mod rfc0033_cached_template_map;
mod rfc0033_fold_state;
mod rfc0033_incremental_fold;
mod rfc0036_window_materialization;
mod rfc0038_file_set_span;
mod rfc0038_template_map_spans;
mod rfc0042_mixed_schema;
mod rfc0044_body_equality;
mod rfc0047_visibility;
mod rfc0050_read_path;
#[cfg(feature = "testing")]
mod rfc0060_refresh;
mod rfc0065_tail_merge;
mod rfc0069_3_degraded_query;
mod rfc0069_6_masked_query;
mod rfc0069_7_predicate_guard;
#[path = "../support/rfc0069_degraded.rs"]
mod rfc0069_fixture;
