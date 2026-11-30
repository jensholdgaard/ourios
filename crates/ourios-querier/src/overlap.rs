//! Which inputs a query must deduplicate by ingest position (RFC 0065 §6.7
//! step 4).
//!
//! Only an input whose positions can meet another input's can hold a
//! record twice, so only those go through the dedup window; every other
//! file is scanned as it would be without a tail. A freshly flushed file
//! holds one ascending run per group, so in steady state only the newest
//! files, beside the tail, are selected.

use datafusion::arrow::array::{Array, PrimitiveArray, RecordBatch};
use datafusion::arrow::compute::{max, min};
use datafusion::arrow::datatypes::{ArrowPrimitiveType, UInt32Type, UInt64Type};
use datafusion::datasource::listing::ListingTableUrl;
use datafusion::prelude::SessionContext;
use futures::StreamExt as _;
use ourios_parquet::columns;
use ourios_parquet::positions::{FilePositions, Span, located_positions};

/// A span wider than this many groups is compared pair by pair instead of
/// being swept group by group: no writer produces one, so it stays rare.
const SWEPT_GROUPS: u32 = 64;

/// A listing split by [`select`]: the files scanned as they are, and those
/// that go through dedup with the tail.
#[derive(Debug, Default)]
pub(crate) struct Split {
    pub(crate) plain: Vec<ListingTableUrl>,
    pub(crate) deduplicated: Vec<ListingTableUrl>,
}

/// Split `urls` by whether their positions can meet another input's, the
/// `tail` rows' included. One file without a tail meets nothing, so it is
/// split without a read; otherwise each footer is read once more.
pub(crate) async fn split(
    ctx: &SessionContext,
    urls: Vec<ListingTableUrl>,
    tail: &[RecordBatch],
) -> Split {
    let tail = tail_positions(tail);
    if urls.len() < 2 && matches!(tail, FilePositions::None) {
        return Split {
            plain: urls,
            deduplicated: Vec::new(),
        };
    }
    let concurrency = ctx
        .state()
        .config_options()
        .execution
        .meta_fetch_concurrency
        .get();
    let reads: Vec<_> = urls.iter().map(|url| file_positions(ctx, url)).collect();
    let files: Vec<FilePositions> = futures::stream::iter(reads)
        .buffered(concurrency)
        .collect()
        .await;
    let mut split = Split::default();
    for (url, deduplicated) in urls.into_iter().zip(select(&files, &tail)) {
        if deduplicated {
            split.deduplicated.push(url);
        } else {
            split.plain.push(url);
        }
    }
    split
}

/// A footer that cannot be read is [`FilePositions::Unknown`]: the file
/// goes through dedup, and its scan reports the failure as it would have.
async fn file_positions(ctx: &SessionContext, url: &ListingTableUrl) -> FilePositions {
    let Ok(store) = ctx.runtime_env().object_store(url.object_store()) else {
        return FilePositions::Unknown;
    };
    located_positions(store.as_ref(), url.prefix())
        .await
        .unwrap_or(FilePositions::Unknown)
}

/// The tail rows' positions, one span per batch.
fn tail_positions(batches: &[RecordBatch]) -> FilePositions {
    let mut spans = Vec::new();
    for batch in batches {
        let groups = primitive::<UInt32Type>(batch, columns::INGEST_GROUP);
        let seqs = primitive::<UInt64Type>(batch, columns::INGEST_SEQ);
        let (Some(groups), Some(seqs)) = (groups, seqs) else {
            return FilePositions::Unknown;
        };
        if let (Some(g0), Some(g1), Some(s0), Some(s1)) =
            (min(groups), max(groups), min(seqs), max(seqs))
        {
            spans.push(Span {
                groups: g0..=g1,
                seqs: s0..=s1,
            });
        }
    }
    if spans.is_empty() {
        FilePositions::None
    } else {
        FilePositions::Spans(spans)
    }
}

fn primitive<'a, T: ArrowPrimitiveType>(
    batch: &'a RecordBatch,
    name: &str,
) -> Option<&'a PrimitiveArray<T>> {
    batch
        .column_by_name(name)?
        .as_any()
        .downcast_ref::<PrimitiveArray<T>>()
}

/// For each of `files`, whether its positions can meet another file's or
/// the `tail`'s: exactly the files whose rows need dedup.
pub(crate) fn select(files: &[FilePositions], tail: &FilePositions) -> Vec<bool> {
    let inputs: Vec<&FilePositions> = files.iter().chain(std::iter::once(tail)).collect();
    let positioned = inputs
        .iter()
        .filter(|p| !matches!(p, FilePositions::None))
        .count();
    if positioned >= 2 && inputs.iter().any(|p| matches!(p, FilePositions::Unknown)) {
        return files
            .iter()
            .map(|p| !matches!(p, FilePositions::None))
            .collect();
    }
    let mut marked = vec![false; inputs.len()];
    let (swept, wide) = entries(&inputs);
    sweep(swept, &mut marked);
    for (input, span) in &wide {
        compare_wide(*input, span, &inputs, &mut marked);
    }
    marked.truncate(files.len());
    marked
}

/// One group's sequence range in one input.
#[derive(Clone, Copy)]
struct Entry {
    group: u32,
    low: u64,
    high: u64,
    input: usize,
}

/// Every span as one entry per group, and the spans too wide to split.
fn entries<'a>(inputs: &[&'a FilePositions]) -> (Vec<Entry>, Vec<(usize, &'a Span)>) {
    let mut swept = Vec::new();
    let mut wide = Vec::new();
    for (input, positions) in inputs.iter().enumerate() {
        let FilePositions::Spans(spans) = positions else {
            continue;
        };
        for span in spans {
            if span.groups.end() - span.groups.start() >= SWEPT_GROUPS {
                wide.push((input, span));
                continue;
            }
            swept.extend(span.groups.clone().map(|group| Entry {
                group,
                low: *span.seqs.start(),
                high: *span.seqs.end(),
                input,
            }));
        }
    }
    (swept, wide)
}

/// Per group, in order of each range's start: a range meets an earlier one
/// of another input exactly when its start is at most the highest end seen
/// among the other inputs. The two highest ends of distinct inputs answer
/// that for every input.
fn sweep(mut entries: Vec<Entry>, marked: &mut [bool]) {
    entries.sort_unstable_by_key(|e| (e.group, e.low));
    let mut group = None;
    let mut highest = Highest::default();
    for entry in entries {
        if group != Some(entry.group) {
            group = Some(entry.group);
            highest = Highest::default();
        }
        if let Some((high, input)) = highest.besides(entry.input)
            && entry.low <= high
        {
            marked[entry.input] = true;
            marked[input] = true;
        }
        highest.offer(entry.high, entry.input);
    }
}

/// The highest range end seen, and the highest of any other input.
#[derive(Default)]
struct Highest {
    first: Option<(u64, usize)>,
    second: Option<(u64, usize)>,
}

impl Highest {
    /// The highest end among inputs other than `input`.
    fn besides(&self, input: usize) -> Option<(u64, usize)> {
        match self.first {
            Some((_, owner)) if owner == input => self.second,
            first => first,
        }
    }

    fn offer(&mut self, high: u64, input: usize) {
        match self.first {
            Some((top, owner)) if owner == input => self.first = Some((top.max(high), owner)),
            Some((top, _)) if high <= top => {
                if self.second.is_none_or(|(second, _)| high > second) {
                    self.second = Some((high, input));
                }
            }
            first => {
                self.second = first;
                self.first = Some((high, input));
            }
        }
    }
}

fn compare_wide(input: usize, span: &Span, inputs: &[&FilePositions], marked: &mut [bool]) {
    for (other, positions) in inputs.iter().enumerate() {
        let FilePositions::Spans(spans) = positions else {
            continue;
        };
        if other != input && spans.iter().any(|s| s.overlaps(span)) {
            marked[input] = true;
            marked[other] = true;
        }
    }
}

#[cfg(test)]
mod tests;
