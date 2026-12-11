//! The published entries a tail replica has applied (RFC 0065 §6.7): which
//! kept rows each hides from later reads, and the file keys those reads
//! are told to list again, until a checkpoint passes them.

use std::collections::{BTreeMap, BTreeSet};

use ourios_wal::Published;

/// One run of a published entry: records `[first, end)` of a batch, named
/// by the entry applied at log index `at`.
#[derive(Debug, Clone, Copy)]
struct Hidden {
    first: u32,
    end: u64,
    at: u64,
}

#[derive(Debug, Default)]
pub(super) struct PublishedFiles {
    /// Each applied entry's key and the highest `seq` it names, by the
    /// entry's log index.
    entries: BTreeMap<u64, (String, u64)>,
    /// The runs of every applied entry, by the batch `seq` they name.
    runs: BTreeMap<u64, Vec<Hidden>>,
}

impl PublishedFiles {
    pub(super) fn record(&mut self, at: u64, published: &Published) {
        self.entries
            .insert(at, (published.key.clone(), published.highest_seq()));
        for run in &published.runs {
            self.runs.entry(run.seq).or_default().push(Hidden {
                first: run.first_index,
                end: u64::from(run.first_index) + u64::from(run.count),
                at,
            });
        }
    }

    /// Whether a read at `read` is served none of the record at `index` of
    /// the batch at `seq`: an entry at or below `read` names it.
    pub(super) fn hides(&self, (seq, index): (u64, u32), read: u64) -> bool {
        self.runs.get(&seq).is_some_and(|runs| {
            runs.iter()
                .any(|run| run.at <= read && run.first <= index && u64::from(index) < run.end)
        })
    }

    /// The keys of the entries at or below `read`, each once, sorted.
    pub(super) fn keys(&self, read: u64) -> Vec<String> {
        let keys: BTreeSet<&String> = self
            .entries
            .range(..=read)
            .map(|(_, (key, _))| key)
            .collect();
        keys.into_iter().cloned().collect()
    }

    /// Forget what a checkpoint at `cut` passes: every run at or below it,
    /// whose rows are no longer kept, and every entry whose highest `seq`
    /// it reaches.
    pub(super) fn retire(&mut self, cut: u64) {
        self.runs = self.runs.split_off(&cut.saturating_add(1));
        self.entries.retain(|_, (_, highest)| *highest > cut);
    }
}
