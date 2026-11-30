//! A data file's ingest positions, read from its footer (RFC 0065 §6.7).
//!
//! The querier counts each record once by its ingest position, but only a
//! file whose positions can meet another input's needs that step: a freshly
//! flushed file holds one ascending run per group, so in steady state only
//! the newest files overlap the tail. Each row group's statistics bound its
//! positions as a [`Span`], so the test costs one ranged read per file and
//! never a row.

use std::future::Future;
use std::ops::RangeInclusive;
use std::path::Path;

use object_store::path::Path as ObjectPath;
use object_store::{GetOptions, GetRange, ObjectStore};

use parquet::errors::ParquetError;
use parquet::file::metadata::{ColumnChunkMetaData, ParquetMetaData, ParquetMetaDataReader};
use parquet::file::statistics::Statistics;

use crate::audit_reader::AuditReaderError;
use crate::columns;
use crate::id_max::FOOTER_PREFETCH_BYTES;
use crate::panic_boundary::guard_decode;
use crate::store::{Store, StoreError, Suffix};

/// Positions within these groups and sequence ranges.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    pub groups: RangeInclusive<u32>,
    pub seqs: RangeInclusive<u64>,
}

impl Span {
    /// Whether a position could lie in both.
    #[must_use]
    pub fn overlaps(&self, other: &Self) -> bool {
        meet(&self.groups, &other.groups) && meet(&self.seqs, &other.seqs)
    }
}

fn meet<T: Ord>(a: &RangeInclusive<T>, b: &RangeInclusive<T>) -> bool {
    a.start() <= b.end() && b.start() <= a.end()
}

/// What a file's footer says about its ingest positions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FilePositions {
    /// No row carries a position: a file without the columns, or one
    /// whose rows have none.
    None,
    /// Every position lies in one of these spans, one per row group with
    /// positioned rows.
    Spans(Vec<Span>),
    /// Some row group's statistics cannot bound its positions.
    Unknown,
}

impl FilePositions {
    /// Whether the two could hold a position in common. Unknown positions
    /// could meet any positioned file; a file without positions meets none.
    #[must_use]
    pub fn overlaps(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::None, _) | (_, Self::None) => false,
            (Self::Unknown, _) | (_, Self::Unknown) => true,
            (Self::Spans(a), Self::Spans(b)) => a.iter().any(|x| b.iter().any(|y| x.overlaps(y))),
        }
    }
}

/// Why a file's positions could not be read.
#[derive(Debug)]
pub enum PositionsError {
    /// Fetching the file's tail failed.
    Store {
        key: String,
        source: Box<StoreError>,
    },
    /// The footer does not parse.
    Decode {
        key: String,
        source: Box<AuditReaderError>,
    },
}

impl std::fmt::Display for PositionsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Store { key, source } => write!(f, "read the footer of {key}: {source}"),
            Self::Decode { key, source } => write!(f, "decode the footer of {key}: {source}"),
        }
    }
}

impl std::error::Error for PositionsError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Store { source, .. } => Some(source.as_ref()),
            Self::Decode { source, .. } => Some(source.as_ref()),
        }
    }
}

/// The ingest positions of the data file at `key`, from its footer.
///
/// # Errors
///
/// [`PositionsError`] when the read fails or the footer does not parse.
pub async fn object_positions(store: &Store, key: &str) -> Result<FilePositions, PositionsError> {
    read_positions(key, |want| store.get_suffix(key, want)).await
}

/// [`object_positions`] over a raw object store, as a query engine holds
/// one, at its full `location`.
///
/// # Errors
///
/// As [`object_positions`].
pub async fn located_positions(
    store: &dyn ObjectStore,
    location: &ObjectPath,
) -> Result<FilePositions, PositionsError> {
    read_positions(location.as_ref(), |want| async move {
        let options = GetOptions::default().with_range(Some(GetRange::Suffix(want)));
        let got = store
            .get_opts(location, options)
            .await
            .map_err(StoreError::Backend)?;
        let object_size = got.meta.size;
        let bytes = got.bytes().await.map_err(StoreError::Backend)?;
        Ok(Suffix { bytes, object_size })
    })
    .await
}

/// Read the footer of the file named `key` through `suffix`, which fetches
/// its last bytes, growing the read until the footer fits.
async fn read_positions<F, R>(key: &str, mut suffix: F) -> Result<FilePositions, PositionsError>
where
    F: FnMut(u64) -> R,
    R: Future<Output = Result<Suffix, StoreError>>,
{
    let mut want = FOOTER_PREFETCH_BYTES;
    loop {
        let tail = suffix(want).await.map_err(|source| PositionsError::Store {
            key: key.to_owned(),
            source: Box::new(source),
        })?;
        let footer =
            footer_positions(Path::new(key), &tail.bytes, tail.object_size).map_err(|source| {
                PositionsError::Decode {
                    key: key.to_owned(),
                    source: Box::new(source),
                }
            })?;
        match footer {
            Footer::Read(positions) => return Ok(positions),
            Footer::NeedsTail(needed) if needed > want => want = needed,
            // The whole object is in hand and still does not parse whole.
            Footer::NeedsTail(_) => return Ok(FilePositions::Unknown),
        }
    }
}

enum Footer {
    Read(FilePositions),
    NeedsTail(u64),
}

fn footer_positions(
    path: &Path,
    tail: &bytes::Bytes,
    object_size: u64,
) -> Result<Footer, AuditReaderError> {
    guard_decode(path, || {
        let mut reader = ParquetMetaDataReader::new();
        match reader.try_parse_sized(tail, object_size) {
            Ok(()) => {}
            Err(ParquetError::NeedMoreData(needed)) => {
                return Ok(Footer::NeedsTail(needed as u64));
            }
            Err(e) => return Err(AuditReaderError::Parquet(e)),
        }
        let metadata = reader.finish().map_err(AuditReaderError::Parquet)?;
        Ok(Footer::Read(metadata_positions(&metadata)))
    })
}

fn metadata_positions(metadata: &ParquetMetaData) -> FilePositions {
    let (Some(group), Some(seq)) = (
        leaf(metadata, columns::INGEST_GROUP),
        leaf(metadata, columns::INGEST_SEQ),
    ) else {
        return FilePositions::None;
    };
    let mut spans = Vec::new();
    for row_group in metadata.row_groups() {
        match (bound(row_group.column(group)), bound(row_group.column(seq))) {
            (_, Bound::Empty) => {}
            (Bound::Range(groups), Bound::Range(seqs)) => {
                let (Ok(low), Ok(high)) =
                    (u32::try_from(*groups.start()), u32::try_from(*groups.end()))
                else {
                    return FilePositions::Unknown;
                };
                spans.push(Span {
                    groups: low..=high,
                    seqs,
                });
            }
            _ => return FilePositions::Unknown,
        }
    }
    if spans.is_empty() {
        FilePositions::None
    } else {
        FilePositions::Spans(spans)
    }
}

fn leaf(metadata: &ParquetMetaData, name: &str) -> Option<usize> {
    metadata
        .file_metadata()
        .schema_descr()
        .columns()
        .iter()
        .position(|column| column.path().parts() == [name])
}

/// What one column chunk's statistics say about its unsigned values.
enum Bound {
    /// Every value is null.
    Empty,
    Range(RangeInclusive<u64>),
    /// No usable statistics.
    Unknown,
}

fn bound(chunk: &ColumnChunkMetaData) -> Bound {
    let Some(stats) = chunk.statistics().and_then(Unsigned::of) else {
        return Bound::Unknown;
    };
    let all_null = u64::try_from(chunk.num_values()).ok() == stats.nulls;
    match (stats.min, stats.max) {
        (Some(min), Some(max)) if stats.exact => Bound::Range(min..=max),
        (None, None) if all_null => Bound::Empty,
        _ => Bound::Unknown,
    }
}

/// An unsigned column's statistics, whatever its physical width.
struct Unsigned {
    min: Option<u64>,
    max: Option<u64>,
    exact: bool,
    nulls: Option<u64>,
}

impl Unsigned {
    fn of(stats: &Statistics) -> Option<Self> {
        match stats {
            Statistics::Int32(s) => Some(Self {
                min: s.min_opt().map(|v| u64::from(v.cast_unsigned())),
                max: s.max_opt().map(|v| u64::from(v.cast_unsigned())),
                exact: s.min_is_exact() && s.max_is_exact(),
                nulls: s.null_count_opt(),
            }),
            Statistics::Int64(s) => Some(Self {
                min: s.min_opt().map(|v| v.cast_unsigned()),
                max: s.max_opt().map(|v| v.cast_unsigned()),
                exact: s.min_is_exact() && s.max_is_exact(),
                nulls: s.null_count_opt(),
            }),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests;
