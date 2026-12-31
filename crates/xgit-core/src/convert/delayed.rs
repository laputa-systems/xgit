//! Files that a long-running filter delivers later, so that it can work on many at once.

use std::collections::BTreeSet;

/// Which files of one checkout are still to come. Upstream `struct delayed_checkout`.
///
/// First convert every file with delays allowed. Then call [`Self::finish_first_round`] and ask
/// each of [`Self::filters`] for its [available blobs](super::Converter::available_blobs) until it
/// has none left, converting each of them again, with empty content.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DelayedCheckout {
    is_retrying: bool,
    filters: BTreeSet<Vec<u8>>,
    paths: BTreeSet<Vec<u8>>,
}

impl DelayedCheckout {
    /// From now on no filter may delay a file. Upstream `CE_RETRY`.
    pub fn finish_first_round(&mut self) {
        self.is_retrying = true;
    }

    /// The commands of the filters that delayed files.
    pub fn filters(&self) -> &BTreeSet<Vec<u8>> {
        &self.filters
    }

    /// The files that were delayed and not yet [removed](Self::remove).
    pub fn paths(&self) -> &BTreeSet<Vec<u8>> {
        &self.paths
    }

    /// Records that the file was written. `false` if it had not been delayed.
    pub fn remove(&mut self, path: &[u8]) -> bool {
        self.paths.remove(path)
    }

    /// Whether the first round is over, so a file is converted again with empty content.
    pub(crate) fn is_retrying(&self) -> bool {
        self.is_retrying
    }

    pub(super) fn is_allowed(&self) -> bool {
        !self.is_retrying
    }

    pub(super) fn insert(&mut self, filter: &[u8], path: &[u8]) {
        self.filters.insert(filter.to_vec());
        self.paths.insert(path.to_vec());
    }
}
