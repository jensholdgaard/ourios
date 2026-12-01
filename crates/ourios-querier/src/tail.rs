//! The replicated WAL's queryable tail (RFC 0065 §6.7): acknowledged rows
//! not yet in the object store, read from the tenant's groups' tail
//! replicas and scanned beside its Parquet files, so a query reads its
//! acks (B14) and counts each record once (B16).
//!
//! The querier holds neither a group's log nor its placement, so it reads
//! the tail through a [`TailSource`] the deployment provides. Per query the
//! order is fixed by §6.7's read: the groups' checkpoint cuts first
//! ([`TailSource::cuts`]), then the Parquet listing, then the rows at or
//! above those cuts ([`TailSource::read`]). A cut read after the listing
//! could pass a file the listing missed, so the order is the contract.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use datafusion::arrow::array::RecordBatch;
use datafusion::common::Column;
use datafusion::dataframe::DataFrame;
use datafusion::datasource::listing::ListingTableUrl;
use datafusion::functions_window::expr_fn::row_number;
use datafusion::logical_expr::{Expr, ExprFunctionExt, cast, lit};
use datafusion::prelude::SessionContext;
use ourios_core::tenant::TenantId;
use ourios_parquet::{PromotedAttributes, columns};

use ourios_miner::tree::parse_template;

use crate::map_flight::MapAcquisition;
use crate::template_map::AcquireTrigger;
use crate::{QueryError, TemplateRegistry, file_set};

/// A [`TailSource`] call in flight.
pub type TailFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, TailError>> + Send + 'a>>;

/// Where a querier reads a tenant's tail.
pub trait TailSource: fmt::Debug + Send + Sync {
    /// The checkpoint cut of each group the tenant is in (§6.7 step 1),
    /// read before the Parquet listing.
    fn cuts<'a>(&'a self, tenant: &'a TenantId) -> TailFuture<'a, Cuts>;

    /// The tenant's rows at or above `cuts` not yet published, and the
    /// keys of its files published above them, as of one quorum-confirmed
    /// read point per group (§6.7 step 3). `window` is the query's time
    /// range, inclusive start and exclusive end, in Unix nanoseconds.
    fn read<'a>(
        &'a self,
        tenant: &'a TenantId,
        cuts: &'a Cuts,
        window: Option<(u64, u64)>,
    ) -> TailFuture<'a, TailRead>;
}

/// What a querier does about the replicated tail.
#[derive(Debug, Clone, Default)]
pub(crate) enum Tailing {
    /// Neither read nor checked: a store no replicated WAL writes to.
    #[default]
    Off,
    /// No tail is read, and every query first checks that the store holds
    /// none (RFC 0065 §3.8).
    Checked(Arc<dyn NoTailCheck>),
    /// The tail is read beside the Parquet files (§6.7).
    Read(Arc<dyn TailSource>),
}

/// How a querier that reads no tail checks before each query that the
/// store holds no replicated WAL whose tail it would have to read
/// (RFC 0065 §3.8). It caches no absence: a layout written after the
/// querier started, and an export acknowledged right after, must fail
/// the next query.
pub trait NoTailCheck: fmt::Debug + Send + Sync {
    /// `Ok` while the store holds no replicated WAL;
    /// [`TailError::NotConfigured`] once it does;
    /// [`TailError::LayoutUnavailable`] when the store cannot say.
    fn check(&self) -> TailFuture<'_, ()>;
}

/// The checkpoint cut of each of a tenant's groups.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Cuts(pub Vec<GroupCut>);

/// One group's checkpoint cut: every row below it is in the object store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GroupCut {
    pub group: u32,
    pub cut: u64,
}

/// What [`TailSource::read`] returns for a tenant.
#[derive(Debug, Clone, Default)]
pub struct TailRead {
    /// Keys of the tenant's files published above the cuts as of the read
    /// points. They are hints: the querier lists their partitions again
    /// rather than reading a key compaction may have retired.
    pub published: Vec<String>,
    /// The unpublished rows, each page an Arrow IPC stream in the record
    /// files' schema with the ingest position columns.
    pub pages: Vec<Vec<u8>>,
    /// The definitions of the templates the rows reference.
    pub templates: Vec<TailTemplate>,
}

/// A template a tail row references, as the audit stream records it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TailTemplate {
    pub template_id: u64,
    pub template_version: u32,
    /// The tokens, as `ourios_miner::tree::format_template` writes them.
    pub template: String,
}

/// Why a [`TailSource`] call did not answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TailError {
    /// A cut is below the oldest row the group's tail keeps: a checkpoint
    /// passed it, so the query reads the cuts and the listing again.
    TooOld { group: u32 },
    /// The group's tail cannot be read.
    Unavailable { group: u32 },
    /// The replicated layout cannot be read, so the tenant's group is not
    /// known (RFC 0065 §3.8).
    LayoutUnavailable,
    /// The store holds a replicated WAL, and this querier reads no tail
    /// (RFC 0065 §3.8).
    NotConfigured,
}

/// The tail rows of `read` as batches in the scan's schema: the record
/// files' columns as stored, the promoted columns of `promoted`, and the
/// ingest position columns, so they union with the Parquet listing by name.
/// A cell that does not decode is kept as stored, so the scan degrades it as
/// it would a file's (RFC 0069 §3.2) rather than fail the query.
pub(crate) fn batches(
    read: &TailRead,
    promoted: &PromotedAttributes,
) -> Result<Vec<RecordBatch>, QueryError> {
    let mut batches = Vec::new();
    for page in &read.pages {
        for batch in ourios_parquet::ipc::decode(page).map_err(storage)? {
            if batch.num_rows() > 0 {
                batches.push(
                    ourios_parquet::with_promoted_columns(&batch, promoted).map_err(storage)?,
                );
            }
        }
    }
    Ok(batches)
}

fn storage(error: impl fmt::Display) -> QueryError {
    QueryError::Storage {
        detail: format!("tail rows: {error}"),
    }
}

/// Why a tail read ended a scan attempt.
pub(crate) enum Failure {
    /// A cut fell below the tail: read the cuts and the listing again.
    TooOld {
        group: u32,
    },
    /// These groups' tails cannot be read.
    Unavailable {
        groups: Vec<u32>,
    },
    Query(QueryError),
}

impl From<Failure> for QueryError {
    fn from(failure: Failure) -> Self {
        match failure {
            Failure::TooOld { group } => Self::Incomplete {
                tail_unavailable: vec![group],
                parquet_unavailable: Vec::new(),
            },
            Failure::Unavailable { groups } => match groups.first() {
                Some(&group) => Self::TailUnavailable { group },
                None => Self::TailLayoutUnavailable,
            },
            Failure::Query(error) => error,
        }
    }
}

impl From<TailError> for Failure {
    fn from(error: TailError) -> Self {
        match error {
            TailError::TooOld { group } => Self::TooOld { group },
            TailError::Unavailable { group } => Self::Unavailable {
                groups: vec![group],
            },
            TailError::LayoutUnavailable => Self::Query(QueryError::TailLayoutUnavailable),
            TailError::NotConfigured => Self::Query(QueryError::TailNotConfigured),
        }
    }
}

impl crate::Querier {
    /// The scan's inputs over the listing `urls` and the `tail` rows. Every
    /// file's footer is read for the schema; only when the files carry
    /// positions are they read again, to choose what goes through dedup.
    pub(crate) async fn scan_inputs(
        &self,
        ctx: &SessionContext,
        urls: Vec<ListingTableUrl>,
        tail: Vec<RecordBatch>,
        tenant: &TenantId,
    ) -> Result<Inputs, QueryError> {
        if urls.is_empty() {
            return Ok(Inputs {
                plain: None,
                deduplicated: Some(frame(ctx, None, tail, tenant)?),
            });
        }
        let (schema, split) = crate::exec::in_infer_schema_phase(tenant, async {
            let schema = crate::exec::union_schema(ctx, &urls, &self.promoted).await?;
            let split = if schema.field_with_name(columns::INGEST_SEQ).is_ok() {
                crate::overlap::split(ctx, urls, &tail).await
            } else {
                crate::overlap::Split {
                    plain: urls,
                    deduplicated: Vec::new(),
                }
            };
            Ok((schema, split))
        })
        .await?;
        let plain = listing(ctx, "logs", split.plain, &schema).await?;
        let positioned = listing(ctx, "logs_positioned", split.deduplicated, &schema).await?;
        let deduplicated = match (positioned, tail.is_empty()) {
            (None, true) => None,
            (positioned, _) => Some(frame(ctx, positioned, tail, tenant)?),
        };
        let plain = match (plain, &deduplicated) {
            // A union lies above it, so each row is located where it is read.
            (Some(plain), Some(_)) => Some(crate::degraded::located(plain)?),
            (Some(plain), None) => Some(frame(ctx, Some(plain), Vec::new(), tenant)?),
            (None, _) => None,
        };
        Ok(Inputs {
            plain,
            deduplicated,
        })
    }

    /// Whether this querier reads a tail beside its Parquet.
    pub(crate) fn reads_tail(&self) -> bool {
        matches!(self.tail, Tailing::Read(_))
    }

    /// §6.7 step 1: the tenant's groups' cuts, read before the listing;
    /// `None` without a tail.
    pub(crate) async fn tail_cuts(&self, tenant: &TenantId) -> Result<Option<Cuts>, Failure> {
        match &self.tail {
            Tailing::Off => Ok(None),
            Tailing::Checked(check) => {
                check.check().await?;
                Ok(None)
            }
            Tailing::Read(source) => Ok(Some(source.cuts(tenant).await?)),
        }
    }

    /// A query that reads no tail: fails when the store holds one it
    /// should (RFC 0065 §3.8).
    pub(crate) async fn check_no_tail(&self) -> Result<(), QueryError> {
        match &self.tail {
            Tailing::Checked(check) => check
                .check()
                .await
                .map_err(|error| Failure::from(error).into()),
            Tailing::Off | Tailing::Read(_) => Ok(()),
        }
    }

    /// §6.7 step 3: the tail at or above `cuts`, and the listing `urls`,
    /// listed again when files were published since it was taken, so their
    /// rows are read from the store (or from compaction's replacement of
    /// them), never from a retired key.
    pub(crate) async fn read_tail(
        &self,
        ctx: &SessionContext,
        scope: file_set::DataScope<'_>,
        cuts: Option<&Cuts>,
        listing: Option<Vec<ListingTableUrl>>,
    ) -> Result<(Option<Vec<ListingTableUrl>>, Option<TailRead>), Failure> {
        let (Tailing::Read(source), Some(cuts)) = (&self.tail, cuts) else {
            return Ok((listing, None));
        };
        let read = source.read(scope.tenant, cuts, scope.window).await?;
        // Without a listing the store cannot be read, so neither can the
        // files published since: they are named, not listed again (§6.7).
        let Some(urls) = listing else {
            return Ok((None, Some(read)));
        };
        if read.published.is_empty() {
            return Ok((Some(urls), Some(read)));
        }
        match file_set::resolve_data_urls(&self.backend, ctx, scope).await {
            Ok(urls) => Ok((Some(urls), Some(read))),
            // The store went down after the listing: the tail answers.
            Err(QueryError::StoreUnavailable { .. }) => Ok((None, Some(read))),
            Err(e) => Err(Failure::Query(e)),
        }
    }
}

/// What an `outage` leaves unread of the store, sorted: the tenant's
/// partition `prefix`, which could not be listed, and the files the `tail`
/// names as published above its cut (RFC 0065 §6.7); nothing otherwise.
pub(crate) fn unreachable_parquet(
    outage: bool,
    prefix: &str,
    tail: Option<&TailRead>,
) -> Vec<String> {
    if !outage {
        return Vec::new();
    }
    let mut keys = vec![format!("{prefix}/")];
    keys.extend(tail.iter().flat_map(|read| read.published.iter().cloned()));
    keys.sort_unstable();
    keys.dedup();
    keys
}

/// The groups of `cuts`, sorted: those whose tail a failed read leaves
/// unread.
pub(crate) fn groups(cuts: Option<&Cuts>) -> Vec<u32> {
    let mut groups: Vec<u32> = cuts
        .map(|cuts| cuts.0.iter().map(|cut| cut.group).collect())
        .unwrap_or_default();
    groups.sort_unstable();
    groups.dedup();
    groups
}

/// A scan's inputs (§6.7 step 4): the files no other input can share a
/// position with, scanned as they are, and the files that can, with the
/// tail rows, which go through dedup by position.
pub(crate) struct Inputs {
    plain: Option<DataFrame>,
    deduplicated: Option<DataFrame>,
}

async fn listing(
    ctx: &SessionContext,
    name: &str,
    urls: Vec<ListingTableUrl>,
    schema: &datafusion::arrow::datatypes::Schema,
) -> Result<Option<DataFrame>, QueryError> {
    if urls.is_empty() {
        return Ok(None);
    }
    crate::exec::union_table(ctx, name, urls, schema.clone())
        .await
        .map(Some)
}

impl Inputs {
    /// Both inputs under `filter`, the deduplicated one counted once per
    /// position, joined by column name; `None` when `filter` proves both
    /// empty.
    pub(crate) fn filtered<F>(self, filter: F) -> Result<Option<DataFrame>, QueryError>
    where
        F: Fn(DataFrame) -> Result<Option<DataFrame>, QueryError>,
    {
        // One scan of both would see every column either has, so a filter
        // compiles the same on each side: a column only one side carries,
        // a promotion only the tail has yet, reads as NULL on the other.
        let (plain, deduplicated) = match (self.plain, self.deduplicated) {
            (Some(plain), Some(deduplicated)) => {
                let deduplicated = typed_as(deduplicated, &plain)?;
                let plain = padded(plain, &deduplicated)?;
                let deduplicated = padded(deduplicated, &plain)?;
                (Some(plain), Some(deduplicated))
            }
            sides => sides,
        };
        let plain = plain.map(&filter).transpose()?.flatten();
        let deduplicated = match deduplicated.map(&filter).transpose()?.flatten() {
            Some(df) => Some(self::deduplicated(df)?),
            None => None,
        };
        match (plain, deduplicated) {
            (Some(plain), Some(deduplicated)) => {
                plain.union_by_name(deduplicated).map(Some).map_err(storage)
            }
            (one, other) => Ok(one.or(other)),
        }
    }
}

/// `df` with a typed NULL column for each column of `other` it lacks.
fn padded(df: DataFrame, other: &DataFrame) -> Result<DataFrame, QueryError> {
    let missing: Vec<_> = other
        .schema()
        .fields()
        .iter()
        .filter(|field| {
            df.schema()
                .field_with_unqualified_name(field.name())
                .is_err()
        })
        .cloned()
        .collect();
    missing.into_iter().try_fold(df, |df, field| {
        let null = datafusion::scalar::ScalarValue::try_from(field.data_type()).map_err(storage)?;
        df.with_column(field.name(), lit(null)).map_err(storage)
    })
}

/// The scan's input: the Parquet `listing`, the tenant's `tail` rows, or
/// both by column name. A tail row of another tenant is dropped, whatever
/// the source returned.
fn frame(
    ctx: &SessionContext,
    listing: Option<DataFrame>,
    tail: Vec<RecordBatch>,
    tenant: &TenantId,
) -> Result<DataFrame, QueryError> {
    if tail.is_empty() {
        let listing = listing.ok_or_else(|| storage("no input to scan"))?;
        // Positions are deduplicated by a window above the scan.
        return if positioned(&listing) {
            crate::degraded::located(listing)
        } else {
            Ok(listing)
        };
    }
    let tail = pages(ctx, tail)?
        .filter(column(columns::TENANT_ID).eq(lit(tenant.as_str())))
        .map_err(storage)?;
    // Locate each input where it is built: a file's row is found by
    // functions the scan resolves, which no window or union above it can.
    let tail = crate::degraded::unlocated(tail)?;
    let Some(listing) = listing else {
        return Ok(tail);
    };
    let listing = crate::degraded::located(listing)?;
    let tail = typed_as(tail, &listing)?;
    listing.union_by_name(tail).map_err(storage)
}

/// The tail's batches as one frame. Pages from tail replicas on different
/// releases can differ in schema, an OPTIONAL column one has and another
/// lacks, so each schema is read on its own and the frames are joined by
/// column name, a missing column read as `NULL`.
fn pages(ctx: &SessionContext, batches: Vec<RecordBatch>) -> Result<DataFrame, QueryError> {
    let mut groups: Vec<Vec<RecordBatch>> = Vec::new();
    for batch in batches {
        match groups
            .iter_mut()
            .find(|group| group[0].schema() == batch.schema())
        {
            Some(group) => group.push(batch),
            None => groups.push(vec![batch]),
        }
    }
    let mut frames = groups
        .into_iter()
        .map(|group| ctx.read_batches(group).map_err(storage));
    let first = frames.next().ok_or_else(|| storage("no tail rows"))??;
    frames.try_fold(first, |joined, frame| {
        joined.union_by_name(frame?).map_err(storage)
    })
}

/// `tail` with each column the listing also has cast to the listing's
/// type: the scan reads strings as views, the tail's batches hold plain
/// strings.
fn typed_as(tail: DataFrame, listing: &DataFrame) -> Result<DataFrame, QueryError> {
    let wanted = listing.schema().clone();
    let projection: Vec<Expr> = tail
        .schema()
        .fields()
        .iter()
        .map(|field| {
            let name = field.name();
            match wanted.field_with_unqualified_name(name) {
                Ok(target) if target.data_type() != field.data_type() => {
                    cast(column(name), target.data_type().clone()).alias(name)
                }
                _ => column(name),
            }
        })
        .collect();
    tail.select(projection).map_err(storage)
}

/// The rank of a row among those sharing its ingest position.
const POSITION_RANK: &str = "__ourios_position_rank";

/// `df` with each ingest position once (B16): a record the tail and a
/// published file both hold, or two live files hold, counts once. Rows
/// without a position, from the local backend, pass unchanged, and a scan
/// with no position columns at all is returned as it is.
fn deduplicated(df: DataFrame) -> Result<DataFrame, QueryError> {
    if !positioned(&df) {
        return Ok(df);
    }
    let key: Vec<Expr> = columns::INGEST_POSITION.iter().map(|c| column(c)).collect();
    let rank = row_number()
        .partition_by(key)
        .build()
        .map_err(storage)?
        .alias(POSITION_RANK);
    let first = column(columns::INGEST_SEQ)
        .is_null()
        .or(column(POSITION_RANK).eq(lit(1_u64)));
    df.window(vec![rank])
        .and_then(|ranked| ranked.filter(first))
        .and_then(|kept| kept.drop_columns(&[POSITION_RANK]))
        .map_err(storage)
}

/// Whether `df` carries the ingest position columns.
fn positioned(df: &DataFrame) -> bool {
    df.schema()
        .field_with_unqualified_name(columns::INGEST_SEQ)
        .is_ok()
}

/// A column by its exact name: promoted columns hold dots, which an
/// identifier would split.
fn column(name: &str) -> Expr {
    Expr::Column(Column::from_name(name))
}

/// `base` with the tail's template definitions it lacks: a tail row's
/// template can be newer than the stored map. A definition the map holds
/// is kept as the map has it; both come from one miner, so they agree.
pub(crate) fn registry_with(
    base: &TemplateRegistry,
    templates: &[TailTemplate],
) -> TemplateRegistry {
    let mut registry = base.clone();
    for template in templates {
        registry
            .entry((template.template_id, template.template_version))
            .or_insert_with(|| parse_template(&template.template));
    }
    registry
}

impl crate::Querier {
    /// What a scan renders against, and the registry `body ==` resolves
    /// against, given the compile-time `acquired` map and whether the
    /// predicate has `body ==`. With a tail, both come from a map acquired
    /// after the tail's read point (RFC 0065 §6.7): a file the scan reads
    /// may have been published since compilation, so the compile-time map
    /// is never reused. Its bytes count toward the session's at once, so a
    /// retried attempt still reports them.
    pub(crate) async fn after_tail_read(
        &self,
        ctx: &SessionContext,
        tenant: &TenantId,
        tail: Option<&TailRead>,
        (acquired, body, outage): (Option<MapAcquisition>, bool, bool),
    ) -> Result<(crate::Rendering, Option<TemplateRegistry>), QueryError> {
        let Some(read) = tail else {
            let rendering = crate::Rendering {
                acquired,
                templates: Vec::new(),
                outage,
            };
            return Ok((rendering, None));
        };
        let (acquired, registry) = if outage {
            // The stored map cannot be read: the tail's definitions alone.
            let registry = body.then(|| registry_with(&TemplateRegistry::new(), &read.templates));
            (None, registry)
        } else if body {
            let (acquisition, registry) = self.tail_registry(tenant, read).await?;
            if let Some(counter) = crate::fetch_count::counter(ctx) {
                counter.add(acquisition.fetched);
            }
            (Some(acquisition), Some(registry))
        } else {
            // Rendering acquires its map after the scan, past the read point.
            (None, None)
        };
        let rendering = crate::Rendering {
            acquired,
            templates: read.templates.clone(),
            outage,
        };
        Ok((rendering, registry))
    }

    /// The map and registry a scan with a tail resolves `body ==` against:
    /// the map acquired after the tail's read point, so every file the scan
    /// reads, listed or published since, has its templates in it, and the
    /// tail's own definitions added (RFC 0065 §6.7).
    pub(crate) async fn tail_registry(
        &self,
        tenant: &TenantId,
        read: &TailRead,
    ) -> Result<(MapAcquisition, TemplateRegistry), QueryError> {
        let acquisition = self
            .template_maps
            .acquire_fetched(&self.backend, tenant, AcquireTrigger::Query)
            .await?;
        let registry = registry_with(acquisition.map.registry(), &read.templates);
        Ok((acquisition, registry))
    }
}
