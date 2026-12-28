//! Shared playlist policy for asynchronous player failures.
use super::{Playlist, Repeat};

impl Playlist {
    pub fn reset_failures(&mut self) {
        self.failed.clear();
    }

    /// Visit each entry at most once per run of errors, even with shuffle
    /// or repeat enabled. A manual selection or normal end starts a new run.
    pub fn after_error(&mut self) -> Option<usize> {
        let cur = self.current?;
        let n = self.items.len();
        if cur >= n { return None; }
        self.failed.insert(cur);
        let start = if self.shuffle { self.random_index() } else { cur + 1 };
        let count = if self.shuffle || self.repeat == Repeat::All { n } else { n - start };
        (0..count).map(|i| (start + i) % n).find(|i| !self.failed.contains(i))
    }

}
