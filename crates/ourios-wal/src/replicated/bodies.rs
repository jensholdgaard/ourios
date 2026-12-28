//! The variable-length control bodies of RFC 0065 §6.5: the published
//! entry (kind `0x05`) and the erasure entry (kind `0x06`). Every integer
//! is little-endian and every string UTF-8 after its byte length.

use super::{REPLICA_LEN, ReplicatedRecordError};

/// The longest object key a published entry names, the store's limit.
pub const MAX_KEY_LEN: usize = 1024;

const RUN_LEN: usize = 8 + 4 + 4;

/// `count` consecutive records of the batch entry at log index `seq`,
/// starting at record `first_index` (RFC 0065 §6.6 positions).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PublishedRun {
    pub seq: u64,
    pub first_index: u32,
    pub count: u32,
}

impl PublishedRun {
    /// The index one past the run's last record.
    fn end(self) -> u64 {
        u64::from(self.first_index) + u64::from(self.count)
    }
}

/// A file the flusher published and the exact positions it holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Published {
    /// The flusher that wrote the file, 16 bytes big-endian.
    pub proposer: [u8; REPLICA_LEN],
    /// The file's object key.
    pub key: String,
    /// The positions, at least one run, ascending and not overlapping.
    pub runs: Vec<PublishedRun>,
}

/// One RFC 0047 §3.6 erasure: the request it belongs to and the rows it
/// matches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Erasure {
    /// The request marker's write time in the store, Unix nanoseconds.
    pub request: u64,
    pub tenant: String,
    /// The promoted column it matches on, `attr.<key>` or `resource.<key>`.
    pub column: String,
    /// The value a record's column must equal; may be empty.
    pub value: String,
}

impl Published {
    /// The control kind a published entry is.
    pub const KIND: u8 = super::KIND_PUBLISHED;

    pub(super) fn body_len(&self) -> usize {
        REPLICA_LEN + 2 + self.key.len() + 4 + self.runs.len() * RUN_LEN
    }

    /// The highest log index any run names.
    #[must_use]
    pub fn highest_seq(&self) -> u64 {
        self.runs.iter().map(|run| run.seq).max().unwrap_or(0)
    }

    pub(super) fn check(&self) -> Result<(), ReplicatedRecordError> {
        let fault = if self.key.is_empty() || self.key.len() > MAX_KEY_LEN {
            Some("key is not 1 to 1024 bytes")
        } else {
            runs_fault(&self.runs)
        };
        fault.map_or(Ok(()), |why| Err(invalid(super::KIND_PUBLISHED, why)))
    }

    pub(super) fn write(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.proposer);
        write_str_u16(out, &self.key);
        let runs = u32::try_from(self.runs.len()).unwrap_or(u32::MAX);
        out.extend_from_slice(&runs.to_le_bytes());
        for run in &self.runs {
            out.extend_from_slice(&run.seq.to_le_bytes());
            out.extend_from_slice(&run.first_index.to_le_bytes());
            out.extend_from_slice(&run.count.to_le_bytes());
        }
    }

    pub(super) fn read(body: &[u8]) -> Result<Self, ReplicatedRecordError> {
        let mut cursor = Cursor::new(super::KIND_PUBLISHED, body);
        let mut proposer = [0; REPLICA_LEN];
        proposer.copy_from_slice(cursor.take(REPLICA_LEN)?);
        let key_len = usize::from(cursor.u16()?);
        let key = cursor.string(key_len)?;
        let count = cursor.u32()?;
        let mut runs = Vec::new();
        for _ in 0..count {
            runs.push(PublishedRun {
                seq: cursor.u64()?,
                first_index: cursor.u32()?,
                count: cursor.u32()?,
            });
        }
        cursor.end()?;
        let published = Self {
            proposer,
            key,
            runs,
        };
        published.check().map(|()| published)
    }
}

impl Erasure {
    /// The control kind an erasure entry is.
    pub const KIND: u8 = super::KIND_ERASURE;

    pub(super) fn body_len(&self) -> usize {
        8 + 2 + self.tenant.len() + 4 + self.column.len() + 2 + self.value.len()
    }

    pub(super) fn check(&self) -> Result<(), ReplicatedRecordError> {
        let invalid = |why| Err(invalid(super::KIND_ERASURE, why));
        if self.tenant.is_empty() || u16::try_from(self.tenant.len()).is_err() {
            return invalid("tenant is not 1 to 65535 bytes");
        }
        if !(self.column.starts_with("attr.") || self.column.starts_with("resource.")) {
            return invalid("column is not attr.<key> or resource.<key>");
        }
        if u32::try_from(self.column.len()).is_err() {
            return invalid("column is longer than 2^32 - 1 bytes");
        }
        if u16::try_from(self.value.len()).is_err() {
            return invalid("value is longer than 65535 bytes");
        }
        Ok(())
    }

    pub(super) fn write(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.request.to_le_bytes());
        write_str_u16(out, &self.tenant);
        let column = u32::try_from(self.column.len()).unwrap_or(u32::MAX);
        out.extend_from_slice(&column.to_le_bytes());
        out.extend_from_slice(self.column.as_bytes());
        write_str_u16(out, &self.value);
    }

    pub(super) fn read(body: &[u8]) -> Result<Self, ReplicatedRecordError> {
        let mut cursor = Cursor::new(super::KIND_ERASURE, body);
        let request = cursor.u64()?;
        let tenant_len = usize::from(cursor.u16()?);
        let tenant = cursor.string(tenant_len)?;
        let column_len = usize::try_from(cursor.u32()?)
            .map_err(|_| invalid(super::KIND_ERASURE, "column length does not fit memory"))?;
        let column = cursor.string(column_len)?;
        let value_len = usize::from(cursor.u16()?);
        let value = cursor.string(value_len)?;
        cursor.end()?;
        let erasure = Self {
            request,
            tenant,
            column,
            value,
        };
        erasure.check().map(|()| erasure)
    }
}

/// Why `runs` cannot be a published entry's: none, too many, a run
/// with no records or past the last index, or two out of order or
/// overlapping.
fn runs_fault(runs: &[PublishedRun]) -> Option<&'static str> {
    if runs.is_empty() || u32::try_from(runs.len()).is_err() {
        return Some("runs is not 1 to 2^32 - 1");
    }
    runs.iter().find_map(|&run| run_fault(run)).or_else(|| {
        let ordered = runs.windows(2).all(|pair| follows(pair[0], pair[1]));
        (!ordered).then_some("runs are out of order or overlap")
    })
}

fn run_fault(run: PublishedRun) -> Option<&'static str> {
    if run.count == 0 {
        Some("a run has no records")
    } else if run.end() > u64::from(u32::MAX) + 1 {
        Some("a run ends past the last record index")
    } else {
        None
    }
}

/// Whether `run` starts past where `before` ends.
fn follows(before: PublishedRun, run: PublishedRun) -> bool {
    run.seq > before.seq || (run.seq == before.seq && u64::from(run.first_index) >= before.end())
}

/// `text`, after its length as a `u16`; [`Published::check`] and
/// [`Erasure::check`] have bounded it.
fn write_str_u16(out: &mut Vec<u8>, text: &str) {
    let len = u16::try_from(text.len()).unwrap_or(u16::MAX);
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(text.as_bytes());
}

fn invalid(kind: u8, why: &'static str) -> ReplicatedRecordError {
    ReplicatedRecordError::InvalidControlBody { kind, why }
}

/// Reads a body front to back, refusing a short or overlong one.
struct Cursor<'a> {
    kind: u8,
    rest: &'a [u8],
}

impl<'a> Cursor<'a> {
    fn new(kind: u8, body: &'a [u8]) -> Self {
        Self { kind, rest: body }
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8], ReplicatedRecordError> {
        if self.rest.len() < len {
            return Err(invalid(self.kind, "the body ends early"));
        }
        let (taken, rest) = self.rest.split_at(len);
        self.rest = rest;
        Ok(taken)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], ReplicatedRecordError> {
        let mut out = [0; N];
        out.copy_from_slice(self.take(N)?);
        Ok(out)
    }

    fn u16(&mut self) -> Result<u16, ReplicatedRecordError> {
        self.array().map(u16::from_le_bytes)
    }

    fn u32(&mut self) -> Result<u32, ReplicatedRecordError> {
        self.array().map(u32::from_le_bytes)
    }

    fn u64(&mut self) -> Result<u64, ReplicatedRecordError> {
        self.array().map(u64::from_le_bytes)
    }

    fn string(&mut self, len: usize) -> Result<String, ReplicatedRecordError> {
        let bytes = self.take(len)?;
        String::from_utf8(bytes.to_vec()).map_err(|_| invalid(self.kind, "a string is not UTF-8"))
    }

    fn end(&self) -> Result<(), ReplicatedRecordError> {
        if self.rest.is_empty() {
            Ok(())
        } else {
            Err(invalid(self.kind, "bytes follow the body"))
        }
    }
}

#[cfg(test)]
mod tests;
