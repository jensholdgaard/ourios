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
    runs: BTreeMap<u64, Runs>,
}

/// One batch's runs, sorted by their first record, and the longest of
/// them, so a lookup visits only runs that can reach the record it asks
/// about.
#[derive(Debug, Default)]
struct Runs {
    sorted: Vec<Hidden>,
    longest: u64,
}

impl Runs {
    fn insert(&mut self, run: Hidden) {
        let at = self.sorted.partition_point(|r| r.first <= run.first);
        self.longest = self.longest.max(run.end - u64::from(run.first));
        self.sorted.insert(at, run);
    }

    /// Whether a run applied at or below `read` covers `index`: the runs
    /// starting at or before it, walked back only while one could still
    /// reach it.
    fn covers(&self, index: u32, read: u64) -> bool {
        let start = self.sorted.partition_point(|r| r.first <= index);
        let index = u64::from(index);
        self.sorted[..start]
            .iter()
            .rev()
            .take_while(|run| u64::from(run.first) + self.longest > index)
            .any(|run| run.at <= read && index < run.end)
    }
}

impl PublishedFiles {
    pub(super) fn record(&mut self, at: u64, published: &Published) {
        self.entries
            .insert(at, (published.key.clone(), published.highest_seq()));
        for run in &published.runs {
            self.runs.entry(run.seq).or_default().insert(Hidden {
                first: run.first_index,
                end: u64::from(run.first_index) + u64::from(run.count),
                at,
            });
        }
    }

    /// Whether a read at `read` is served none of the record at `index` of
    /// the batch at `seq`: an entry at or below `read` names it.
    pub(super) fn hides(&self, (seq, index): (u64, u32), read: u64) -> bool {
        self.runs
            .get(&seq)
            .is_some_and(|runs| runs.covers(index, read))
    }

    /// The keys under `prefix` of the entries at or below `read`, each
    /// once, sorted.
    pub(super) fn keys(&self, read: u64, prefix: &str) -> Vec<String> {
        let keys: BTreeSet<&String> = self
            .entries
            .range(..=read)
            .map(|(_, (key, _))| key)
            .filter(|key| key.starts_with(prefix))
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

#[cfg(test)]
mod tests {
    use ourios_wal::{Published, PublishedRun};

    use super::PublishedFiles;

    fn entry(key: &str, runs: &[(u64, u32, u32)]) -> Published {
        Published {
            proposer: [1; 16],
            key: key.to_owned(),
            runs: runs
                .iter()
                .map(|&(seq, first_index, count)| PublishedRun {
                    seq,
                    first_index,
                    count,
                })
                .collect(),
        }
    }

    /// A long run that starts earlier covers a record past a shorter run
    /// that starts later, and an entry above the read point hides nothing:
    /// the sorted walk stops early only once no run can reach the record.
    #[test]
    fn an_earlier_longer_run_is_found_past_a_later_shorter_one() {
        let mut files = PublishedFiles::default();
        files.record(7, &entry("a", &[(5, 0, 10)]));
        files.record(9, &entry("b", &[(5, 3, 1), (5, 20, 2)]));

        assert!(files.hides((5, 6), 7), "the long run, at or below the read");
        assert!(!files.hides((5, 6), 6), "both entries above the read");
        assert!(files.hides((5, 3), 9));
        assert!(!files.hides((5, 12), 9), "past every run");
        assert!(files.hides((5, 21), 9));
        assert!(!files.hides((5, 21), 8), "only entry b names it");
        assert!(!files.hides((6, 0), 9), "another batch");
    }
}
