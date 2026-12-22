//! The erasure entries a tail replica has applied (RFC 0065 §6.7): which
//! kept rows each request hides from every read, until a checkpoint passes
//! its cutoff.

use std::collections::BTreeMap;

use ourios_core::record::MinedRecord;
use ourios_parquet::promoted::{ATTR_PREFIX, RESOURCE_PREFIX, project_string_value};
use ourios_wal::Erasure;

use super::super::mining::MinedRow;

/// One request: the promoted column it reads, the value a row's column
/// must equal, and its marker's write time. A request is identified by
/// its tenant, column, value and `request` together, never by `request`
/// alone.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Predicate {
    column: Column,
    value: String,
    request: u64,
}

/// A promoted column, split by attribute family.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Column {
    Attribute(String),
    Resource(String),
}

impl Column {
    /// `attr.<key>` or `resource.<key>`; the codec refuses any other.
    fn parse(column: &str) -> Option<Self> {
        column
            .strip_prefix(ATTR_PREFIX)
            .map(|key| Self::Attribute(key.to_owned()))
            .or_else(|| {
                column
                    .strip_prefix(RESOURCE_PREFIX)
                    .map(|key| Self::Resource(key.to_owned()))
            })
    }

    fn value<'a>(&self, record: &'a MinedRecord) -> Option<&'a str> {
        match self {
            Self::Attribute(key) => project_string_value(&record.attributes, key),
            Self::Resource(key) => project_string_value(&record.resource_attributes, key),
        }
    }
}

/// The applied erasure entries, by tenant and request.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(in crate::replicated::raft) struct Erasures {
    /// Each tenant's requests with the cutoff of each: the latest entry's
    /// log index.
    by_tenant: BTreeMap<String, BTreeMap<Predicate, u64>>,
}

impl Erasures {
    /// Record `erasure`, applied at log index `at`, as its request's
    /// cutoff.
    pub(super) fn record(&mut self, at: u64, erasure: &Erasure) {
        let Some(column) = Column::parse(&erasure.column) else {
            return;
        };
        let predicate = Predicate {
            column,
            value: erasure.value.clone(),
            request: erasure.request,
        };
        let cutoff = self
            .by_tenant
            .entry(erasure.tenant.clone())
            .or_default()
            .entry(predicate)
            .or_default();
        *cutoff = (*cutoff).max(at);
    }

    /// Whether a request of `row`'s tenant whose cutoff is above the row's
    /// batch matches it.
    pub(in crate::replicated::raft) fn hides(&self, row: &MinedRow) -> bool {
        self.matches(&row.record, row.position.seq)
    }

    /// Whether a request of `record`'s tenant whose cutoff is above `seq`,
    /// the log index of the batch it was mined from, matches it.
    pub(in crate::replicated::raft) fn matches(&self, record: &MinedRecord, seq: u64) -> bool {
        self.by_tenant
            .get(record.tenant_id.as_str())
            .is_some_and(|requests| {
                requests.iter().any(|(predicate, &cutoff)| {
                    seq < cutoff && predicate.column.value(record) == Some(predicate.value.as_str())
                })
            })
    }

    /// Whether no request is in force.
    pub(in crate::replicated::raft) fn is_empty(&self) -> bool {
        self.by_tenant.is_empty()
    }

    /// Forget each request whose cutoff a checkpoint at `cut` reaches:
    /// every row below it is in the store, served from it alone.
    pub(super) fn retire(&mut self, cut: u64) {
        for requests in self.by_tenant.values_mut() {
            requests.retain(|_, cutoff| *cutoff > cut);
        }
        self.by_tenant.retain(|_, requests| !requests.is_empty());
    }
}

#[cfg(test)]
mod tests;
