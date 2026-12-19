//! A stored-file observer that fails on a file is named by
//! `ourios.receiver.publish.observer.error`, `error.type` `panic`, once per
//! file, and the write goes on (RFC 0065 §6.7's published-entry hook).

use std::sync::Arc;
use std::time::Duration;

use ourios_core::audit::{
    AuditEvent, AuditPayload, AuditSink as _, TemplateChange, hash_triggering_line,
};
use ourios_core::record::{BodyKind, MinedRecord, RecordSink};
use ourios_core::tenant::TenantId;
use ourios_ingester::audit_sink::{BufferingAuditSink, SharedParquetAuditSink};
use ourios_ingester::publish::PublishCoordinator;
use ourios_ingester::record_sink::{FlushConfig, ParquetRecordSink, SharedParquetSink};
use ourios_parquet::Store;
use ourios_semconv as semconv;
use ourios_telemetry::live_check::{self, Checked, EventSpec};

use crate::harness::{harness, serial};

const OBSERVER_ERROR: EventSpec = EventSpec {
    name: semconv::EVENT_OURIOS_RECEIVER_PUBLISH_OBSERVER_ERROR,
    required: &["error.type"],
    optional: &[],
};

fn record(tenant: &str) -> MinedRecord {
    MinedRecord {
        tenant_id: TenantId::new(tenant),
        template_id: 1,
        template_version: 1,
        severity_number: 9,
        severity_text: None,
        scope_name: None,
        scope_version: None,
        scope_attributes: Vec::new(),
        resource_schema_url: None,
        scope_schema_url: None,
        time_unix_nano: 1_750_000_000_000_000_000,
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
        ingest_position: None,
    }
}

fn created(tenant: &str) -> AuditEvent {
    AuditEvent {
        tenant_id: TenantId::new(tenant),
        timestamp: std::time::UNIX_EPOCH + Duration::from_secs(1_750_000_000),
        payload: AuditPayload::Template {
            template_id: 1,
            triggering_line_hash: hash_triggering_line(b"line"),
            triggering_line_sample: Some("line".to_owned()),
            change: TemplateChange::Created {
                new_template: "line".to_owned(),
            },
        },
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failing_observer_is_named_per_file_and_is_registry_conformant() {
    let _serial = serial().await;
    let dir = tempfile::TempDir::new().expect("temp");
    for root in ["data", "audit"] {
        std::fs::create_dir_all(dir.path().join(root)).expect("store root");
    }
    let records = SharedParquetSink::new(ParquetRecordSink::new(
        Store::local(dir.path().join("data")).expect("data store"),
        FlushConfig {
            target_bytes: usize::MAX,
            max_buffer_age: Duration::ZERO,
            ceiling_bytes: usize::MAX,
        },
    ));
    let audit = SharedParquetAuditSink::new(BufferingAuditSink::new(
        Store::local(dir.path().join("audit")).expect("audit store"),
        1024,
    ));
    let coordinator = PublishCoordinator::new(records.clone(), audit.clone()).with_stored_files(
        Arc::new(|_: &str, _: &[MinedRecord]| panic!("observer defect")),
    );
    for tenant in ["acme", "globex"] {
        records.clone().emit(record(tenant));
        audit.clone().emit(created(tenant));
    }

    assert!(coordinator.write_ordered(coordinator.drain_aged(), "age"));

    let events = harness().events();
    let failed: Vec<_> = events
        .iter()
        .filter(|e| e.name == OBSERVER_ERROR.name)
        .map(|e| e.error_type().map(str::to_owned))
        .collect();
    assert_eq!(
        failed,
        vec![Some("panic".to_owned()); 2],
        "one event per stored file: {events:#?}"
    );
    let checked = live_check::live_check(&events, &[OBSERVER_ERROR])
        .expect("the observer event is registry-conformant");
    if checked == Checked::SpecOnly {
        eprintln!("weaver is not configured here; checked the event against its spec only");
    }
}
