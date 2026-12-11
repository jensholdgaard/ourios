//! The group miner's and the leader's reads of the log, answered from
//! the in-memory index.

use super::super::mining::{self, GroupLogRead};
use super::super::types::Entry;
use super::{GroupLogReader, lock_index};

impl GroupLogRead for GroupLogReader {
    fn entry(&self, index: u64) -> Option<Entry> {
        lock_index(&self.index).entries.get(&index).cloned()
    }

    fn is_batch(&self, index: u64) -> bool {
        lock_index(&self.index)
            .entries
            .get(&index)
            .is_some_and(mining::is_batch)
    }
}
