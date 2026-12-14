//! Low-level file operations a host needs from the place files live (ADR 0018).
//!
//! A [`Backend`] knows nothing about vector clocks, tombstones or conflicts.
//! It lists, reads, stages writes and moves things around inside a confined
//! root, and reports failures as [`StorageError`] where the caller can act on
//! the kind. [`crate::synced::Synced`] puts the Nexus rules on top, so the
//! same rules apply to a local directory and to an Android SAF tree.
//!
//! Paths are relative to the served root. Implementations must reject paths
//! that escape it (`PermissionDenied`).

use std::future::Future;

use anyhow::Result;
use tokio_stream::Stream;

use crate::storage::FileEntry;

pub trait Backend: Send + Sync {
    /// A write that has been fully received but not yet put in place. Dropping
    /// it without calling [`Backend::commit`] must discard the data.
    type Staged: Send;

    /// Lists the children of the directory at `path`.
    fn list(&self, path: &str) -> impl Future<Output = Result<Vec<FileEntry>>> + Send;

    /// Returns the entry at `path`, `None` if nothing is there. A path that
    /// escapes the root is `PermissionDenied`.
    fn stat(&self, path: &str) -> impl Future<Output = Result<Option<FileEntry>>> + Send;

    /// Reads up to `length` bytes at `offset`; shorter only at end of file.
    fn read(
        &self,
        path: &str,
        offset: u64,
        length: u64,
    ) -> impl Future<Output = Result<Vec<u8>>> + Send;

    /// Receives `chunks` into a staged write for a file that will live at
    /// `path`. Fails early if the parent of `path` is missing or outside the
    /// root. An empty stream stages an empty file.
    fn stage<S>(&self, path: &str, chunks: S) -> impl Future<Output = Result<Self::Staged>> + Send
    where
        S: Stream<Item = Result<Vec<u8>>> + Send + Unpin;

    /// Puts a staged write at `path`, replacing whatever file is there.
    fn commit(&self, staged: Self::Staged, path: &str) -> impl Future<Output = Result<()>> + Send;

    /// Creates the directory `path`; its parent must exist.
    fn create_dir(&self, path: &str) -> impl Future<Output = Result<()>> + Send;

    /// Creates `path` and any missing parents.
    fn create_dir_all(&self, path: &str) -> impl Future<Output = Result<()>> + Send;

    /// Removes the file at `path`.
    fn remove_file(&self, path: &str) -> impl Future<Output = Result<()>> + Send;

    /// Moves `old` to `new`, a file or a directory.
    fn rename(&self, old: &str, new: &str) -> impl Future<Output = Result<()>> + Send;
}
