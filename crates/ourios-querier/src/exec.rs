//! Shared `DataFusion` execution seams (epic #745 wave 2): the one
//! plan→collect→stats→spans path every query takes, and the one
//! listing-table registration whose schema handling is an explicit,
//! reviewable argument instead of a per-call-site accident.

// Split from the crate root's call sites; the parent scope is the
// import surface so every referenced name resolves unchanged.
#[allow(clippy::wildcard_imports)]
use super::*;
use futures::{StreamExt, TryStreamExt};
use ourios_parquet::PromotedAttributes;

/// The session every query path runs on.
///
/// `execution.collect_statistics` is **off** deliberately (RFC 0021
/// §3.2a). With it on, `DataFusion` substitutes columns that per-file
/// statistics prove constant — and folding an all-NULL column to a
/// NULL literal collapses predicates like `body == "…"` to a bare
/// constant, which leaves no column reference for a pruning predicate
/// to be built over, so the row groups are scanned instead of skipped
/// (upstream apache/datafusion#24769, fix proposed in #24770). That
/// defeats pillar #1 on exactly the queries RFC 0044 exists to make
/// fast. Collection also costs a per-file footer read at plan time,
/// which a many-file log store pays on every query.
///
/// The same constant substitution also returns wrong values: Parquet
/// float min/max leave NaN out, so a float column of one value plus NaNs
/// reads back as that value (apache/datafusion#26490), which would break
/// OTLP fidelity for promoted `Float64` attributes. The
/// `nan_promoted_float` test pins that.
///
/// Keep this override until both upstream bugs are fixed in a release we
/// depend on (#24769's remaining case is apache/datafusion#27415). The
/// RFC0044.7/.8 and RFC0007.1 pruning tests and the NaN test are the gate.
///
/// Each session also carries a [`crate::fetch_count::FetchCounter`]: the local
/// filesystem it reads through is wrapped to count fetched bytes, as is
/// the S3 store `object_store_urls` registers on it.
pub(crate) fn session() -> SessionContext {
    let counter = Arc::new(crate::fetch_count::FetchCounter::default());
    let mut config = datafusion::prelude::SessionConfig::new().with_extension(Arc::clone(&counter));
    config.options_mut().execution.collect_statistics = false;
    let ctx = SessionContext::new_with_config(config);
    let local = datafusion::execution::object_store::ObjectStoreUrl::local_filesystem();
    ctx.register_object_store(
        local.as_ref(),
        Arc::new(crate::fetch_count::CountingStore::new(
            Arc::new(datafusion::object_store::local::LocalFileSystem::new()),
            counter,
        )),
    );
    ctx
}

#[cfg(test)]
mod session_tests {
    #[test]
    fn the_shared_session_disables_statistics_collection() {
        let ctx = super::session();
        assert!(
            !ctx.state().config().options().execution.collect_statistics,
            "collect_statistics must stay off until apache/datafusion#24769 is \
             fixed in a release we depend on (see session())"
        );
    }
}

/// Register `urls` as listing table `name` on `ctx` and return its
/// `DataFrame`. **Tenancy** is not a parameter here by design: the
/// §3.7 scope is enforced where URLs are *resolved* (the tenant-
/// prefixed `resolve_data_urls` / `audit_table_urls`), plus the
/// audit path's row-level guard — this helper receives
/// already-scoped URLs, and a `TenantId` parameter it never used
/// would be false reassurance. `DataFusion`'s default `Utf8View`/`BinaryView`
/// representations are fine on either path: the shared RFC 0005
/// decoder handles both view and plain string/binary arrays
/// (RFC 0021 / RFC0021.4), so no `schema_force_view_types` override
/// is needed.
///
/// The schema is the **first file's**: the audit path's files share one
/// schema by construction (the RFC 0005 §3.7 writer). The data path's files
/// do not, so it merges every file's with [`union_schema`].
pub(crate) async fn register_listing_table(
    ctx: &SessionContext,
    name: &str,
    urls: Vec<ListingTableUrl>,
) -> Result<datafusion::dataframe::DataFrame, QueryError> {
    let config = ListingTableConfig::new_with_multi_paths(urls)
        .with_listing_options(parquet_listing())
        .infer_schema(&ctx.state())
        .await
        .map_err(storage_err)?;
    register(ctx, name, config).await
}

fn parquet_listing() -> ListingOptions {
    ListingOptions::new(Arc::new(ParquetFormat::default())).with_file_extension(".parquet")
}

/// The union of `urls`' file schemas, the data path's table schema.
///
/// The union is load-bearing (RFC0007.4 / RFC 0005 §3.9, and since RFC 0022
/// for predicate compilation: `attr_match` gates the promoted-column arms on
/// the post-union schema). A bare `ListingTableConfig::infer_schema` infers
/// from the *first* table path only, one arbitrary file with per-file URLs,
/// so this infers per file and merges, reading up to
/// `execution.meta_fetch_concurrency` footers at once. RFC 0042 §3.3: a
/// declared promoted key's class fixes its union-schema type; an undeclared
/// promoted-column conflict resolves to Utf8; the per-file expression adapter
/// ([`union_table`]) reads a type-mismatched promoted column as absent (typed
/// NULL) — `DataFusion`'s default adapter would cast, and Arrow's safe
/// Utf8→Int64 cast *parses* string content, the coercion §3.3 forbids.
pub(crate) async fn union_schema(
    ctx: &SessionContext,
    urls: &[ListingTableUrl],
    promoted: &PromotedAttributes,
) -> Result<datafusion::arrow::datatypes::Schema, QueryError> {
    let options = parquet_listing();
    // A footer read per file, so one at a time a many-file query waits out
    // the sum of the round trips. `buffered` keeps the results in `urls`
    // order: the merge sees what the serial loop fed it.
    let state = ctx.state();
    let concurrency = state
        .config_options()
        .execution
        .meta_fetch_concurrency
        .get();
    // Collected before streaming: a `map` closure over borrowed URLs makes
    // the future fail the `Send` bound a spawned query needs ("FnOnce is
    // not general enough").
    let reads: Vec<_> = urls
        .iter()
        .map(|url| options.infer_schema(&state, url))
        .collect();
    let schemas: Vec<datafusion::arrow::datatypes::Schema> = futures::stream::iter(reads)
        .buffered(concurrency)
        .map_ok(|schema| schema.as_ref().clone())
        .try_collect()
        .await
        .map_err(storage_err)?;
    schema_adapt::merge_scanned_schemas(schemas, promoted)
        .map_err(|detail| QueryError::Storage { detail })
}

/// Register `urls` as listing table `name` read as `schema`, which
/// [`union_schema`] inferred for them or a superset of them.
pub(crate) async fn union_table(
    ctx: &SessionContext,
    name: &str,
    urls: Vec<ListingTableUrl>,
    schema: datafusion::arrow::datatypes::Schema,
) -> Result<datafusion::dataframe::DataFrame, QueryError> {
    let config = ListingTableConfig::new_with_multi_paths(urls)
        .with_listing_options(parquet_listing())
        .with_schema(Arc::new(schema))
        .with_expr_adapter_factory(Arc::new(schema_adapt::PromotedNoCoercionFactory));
    register(ctx, name, config).await
}

async fn register(
    ctx: &SessionContext,
    name: &str,
    config: ListingTableConfig,
) -> Result<datafusion::dataframe::DataFrame, QueryError> {
    let table = ListingTable::try_new(config).map_err(storage_err)?;
    ctx.register_table(name, Arc::new(table))
        .map_err(storage_err)?;
    ctx.table(name).await.map_err(storage_err)
}

/// The data path's [`union_schema`], as the RFC 0038 §3.7.2 `infer schema`
/// phase: every resolved file's `HEAD` and footer read happen here, before
/// the scan, and would otherwise sit under the query's root with no span.
pub(crate) async fn infer_logs_schema(
    ctx: &SessionContext,
    urls: &[ListingTableUrl],
    promoted: &PromotedAttributes,
    tenant: &TenantId,
) -> Result<datafusion::arrow::datatypes::Schema, QueryError> {
    let span = tracing::info_span!(
        "infer schema",
        otel.kind = "internal",
        ourios.tenant = tenant.as_str(),
        otel.status_code = tracing::field::Empty,
        error.type = tracing::field::Empty,
    );
    // Boxed: the phase wrappers inline the whole inference into every
    // query future that awaits it.
    let inferred = Box::pin(union_schema(ctx, urls, promoted));
    crate::phase::in_phase_async(&span, inferred)
        .await
        .inspect_err(|e| {
            ourios_core::telemetry::record_span_error(&span, crate::template_map::error_type(e));
        })
}

/// The one execution path: physical-plan the frame, collect it, and
/// account for it — [`scan_stats`] plus the RFC 0040 operator spans,
/// which every call site MUST record (this helper replaced five
/// copy-paste sites whose only guard was discipline).
pub(crate) async fn execute_plan(
    df: datafusion::dataframe::DataFrame,
    task_ctx: Arc<datafusion::execution::TaskContext>,
) -> Result<(Vec<RecordBatch>, QueryStats), QueryError> {
    let plan = df.create_physical_plan().await.map_err(storage_err)?;
    let batches = datafusion::physical_plan::collect(Arc::clone(&plan), task_ctx)
        .await
        .map_err(storage_err)?;
    let stats = scan_stats(plan.as_ref());
    record_operator_spans(plan.as_ref());
    Ok((batches, stats))
}

/// Count the filtered frame's rows via an aggregate, so the heavy
/// `attributes` / `params` / `body` columns are never materialised
/// (projection pushdown). The physical plan is built and executed through
/// [`execute_plan`] (rather than `df.count()`) so the scan's pruning
/// metrics can be read off the retained plan.
pub(crate) async fn count_scan(
    df: datafusion::dataframe::DataFrame,
    ctx: &SessionContext,
) -> Result<(u64, QueryStats), QueryError> {
    let counted = df
        .aggregate(vec![], vec![count(lit(1_i64)).alias("n")])
        .map_err(storage_err)?;
    let (batches, stats) = execute_plan(counted, ctx.task_ctx()).await?;
    Ok((count_value(&batches)?, stats))
}

#[cfg(test)]
mod tests {
    #[allow(clippy::wildcard_imports)]
    use super::*;
    use arrow_array::{ArrayRef, Int64Array, StringArray};
    use arrow_schema::{DataType, Field, Schema};
    use parquet::arrow::ArrowWriter;

    /// The data path's table: the union of `urls`' schemas.
    async fn union_listing(
        ctx: &SessionContext,
        name: &str,
        urls: Vec<ListingTableUrl>,
        promoted: &PromotedAttributes,
    ) -> Result<datafusion::dataframe::DataFrame, QueryError> {
        let schema = union_schema(ctx, &urls, promoted).await?;
        union_table(ctx, name, urls, schema).await
    }

    /// Write a one-batch parquet file at `path` with the given fields.
    fn write_file(path: &std::path::Path, fields: Vec<Field>, batch_cols: Vec<ArrayRef>) {
        let schema = Arc::new(Schema::new(fields));
        let batch = RecordBatch::try_new(schema.clone(), batch_cols).expect("batch");
        let file = std::fs::File::create(path).expect("create");
        let mut w = ArrowWriter::try_new(file, schema, None).expect("writer");
        w.write(&batch).expect("write");
        w.close().expect("close");
    }

    fn two_divergent_files(dir: &std::path::Path) -> Vec<ListingTableUrl> {
        // File A: shared + only_a. File B: shared + only_b — the shape
        // the union mode exists for and the infer mode is blind to.
        let a = dir.join("a.parquet");
        let b = dir.join("b.parquet");
        write_file(
            &a,
            vec![
                Field::new("shared", DataType::Int64, false),
                Field::new("only_a", DataType::Utf8, true),
            ],
            vec![
                Arc::new(Int64Array::from(vec![1_i64])),
                Arc::new(StringArray::from(vec![Some("x")])),
            ],
        );
        write_file(
            &b,
            vec![
                Field::new("shared", DataType::Int64, false),
                Field::new("only_b", DataType::Utf8, true),
            ],
            vec![
                Arc::new(Int64Array::from(vec![2_i64])),
                Arc::new(StringArray::from(vec![Some("y")])),
            ],
        );
        vec![
            ListingTableUrl::parse(a.display().to_string()).expect("url a"),
            ListingTableUrl::parse(b.display().to_string()).expect("url b"),
        ]
    }

    /// The data path's union sees every scanned file's columns;
    /// [`register_listing_table`] is the documented first-file-only
    /// shape the audit path chooses.
    #[tokio::test]
    async fn union_merges_where_infer_takes_the_first_file() {
        let dir = tempfile::tempdir().expect("tmp");
        let promoted = PromotedAttributes::default();

        let ctx = SessionContext::new();
        let df = union_listing(&ctx, "union_t", two_divergent_files(dir.path()), &promoted)
            .await
            .expect("union registers");
        let names: Vec<_> = df
            .schema()
            .fields()
            .iter()
            .map(|f| f.name().clone())
            .collect();
        assert!(names.contains(&"only_a".to_string()) && names.contains(&"only_b".to_string()));

        let ctx = SessionContext::new();
        let df = register_listing_table(&ctx, "infer_t", two_divergent_files(dir.path()))
            .await
            .expect("infer registers");
        let names: Vec<_> = df
            .schema()
            .fields()
            .iter()
            .map(|f| f.name().clone())
            .collect();
        assert!(
            names.contains(&"only_a".to_string()) && !names.contains(&"only_b".to_string()),
            "infer is first-file-only by contract: {names:?}",
        );
    }

    /// `Union` reads the files' footers concurrently, yet merges them in
    /// URL order: with later files answering first, the union's field
    /// order is still first appearance in `urls`.
    #[tokio::test]
    async fn union_reads_footers_concurrently_and_merges_in_url_order() {
        const FILES: usize = 8;
        // A later file answers sooner, so completion order is reversed.
        fn reversed(key: &str) -> std::time::Duration {
            let index = key
                .trim_end_matches(".parquet")
                .rsplit('f')
                .next()
                .and_then(|n| n.parse::<u64>().ok())
                .unwrap_or(0);
            std::time::Duration::from_millis((8 - index) * 15)
        }

        let dir = tempfile::tempdir().expect("tmp");
        for i in 0..FILES {
            write_file(
                &dir.path().join(format!("f{i}.parquet")),
                vec![Field::new(format!("only_{i}"), DataType::Int64, false)],
                vec![Arc::new(Int64Array::from(vec![1_i64]))],
            );
        }
        let local = Arc::new(
            datafusion::object_store::local::LocalFileSystem::new_with_prefix(dir.path())
                .expect("local store"),
        );
        let slow = crate::test_support::SlowStore::new(local, reversed, None);
        let ctx = SessionContext::new();
        let store_url = datafusion::execution::object_store::ObjectStoreUrl::parse("slow://bucket")
            .expect("store url");
        ctx.register_object_store(store_url.as_ref(), Arc::new(slow.clone()));
        let urls = (0..FILES)
            .map(|i| ListingTableUrl::parse(format!("slow://bucket/f{i}.parquet")).expect("url"))
            .collect();

        let promoted = PromotedAttributes::default();
        let df = union_listing(&ctx, "t", urls, &promoted)
            .await
            .expect("registers");

        let names: Vec<_> = df
            .schema()
            .fields()
            .iter()
            .map(|f| f.name().clone())
            .collect();
        let expected: Vec<_> = (0..FILES).map(|i| format!("only_{i}")).collect();
        assert_eq!(names, expected, "the union keeps URL order");
        assert!(
            slow.max_in_flight() > 1,
            "footer reads overlap, got {} in flight at most",
            slow.max_in_flight(),
        );
    }

    /// The one execution path returns the collected batches AND the
    /// scan accounting — a call site cannot take one without the
    /// other (the RFC 0040 property this helper exists to enforce).
    #[tokio::test]
    async fn execute_plan_returns_batches_with_scan_stats() {
        let dir = tempfile::tempdir().expect("tmp");
        let promoted = PromotedAttributes::default();
        let ctx = SessionContext::new();
        let df = union_listing(&ctx, "t", two_divergent_files(dir.path()), &promoted)
            .await
            .expect("registers");
        let (batches, stats) = execute_plan(df, ctx.task_ctx()).await.expect("executes");
        let rows: usize = batches.iter().map(RecordBatch::num_rows).sum();
        assert_eq!(rows, 2, "both files' rows collected");
        assert!(
            stats.row_groups_scanned > 0,
            "the scan is accounted: {stats:?}",
        );
    }
}
