//! Transport-independent view of the host's file operations (ADR 0017).
//!
//! The signatures mirror the `nexus.fs.v1.FileService` gRPC service but use
//! plain Rust types, so they can be called from the host binary, from tests, or
//! from a future Android host.
//!
//! Implementations:
//!   - [`crate::synced::Synced`]: the conflict rules over any
//!     [`crate::backend::Backend`], such as [`crate::local_fs::LocalFs`].
//!   - An Android (Storage Access Framework) implementation is not written yet.

use std::fmt;
use std::future::Future;

use anyhow::Result;
pub use nexus_common::VectorClock;
use tokio_stream::Stream;

/// File operations a Nexus host offers. Paths are relative to the served root.
///
/// Mutations carry the writer's vector clock for the path, already incremented
/// for this operation (ADR 0005).
pub trait Storage: Send + Sync {
    /// Lists the children of the directory at `path`.
    fn list_dir(&self, path: &str) -> impl Future<Output = Result<Vec<FileEntry>>> + Send;

    /// Returns the entry at `path` and its clock, or `None` if it does not exist.
    fn stat(
        &self,
        path: &str,
    ) -> impl Future<Output = Result<Option<(FileEntry, VectorClock)>>> + Send;

    /// Reads up to `length` bytes at `offset`; shorter only at end of file.
    fn read_file(
        &self,
        path: &str,
        offset: u64,
        length: u64,
    ) -> impl Future<Output = Result<Vec<u8>>> + Send;

    /// Replaces the contents of the file at `path`.
    fn write_file(
        &self,
        path: &str,
        data: &[u8],
        clock: &VectorClock,
        writer_device_id: &str,
    ) -> impl Future<Output = Result<Outcome<WriteResult>>> + Send;

    /// Replaces the contents of the file at `path` from a stream of chunks,
    /// without holding the whole file in memory (ADR 0010). An empty stream
    /// writes an empty file.
    fn write_file_stream<S>(
        &self,
        path: &str,
        chunks: S,
        clock: &VectorClock,
        writer_device_id: &str,
    ) -> impl Future<Output = Result<Outcome<WriteResult>>> + Send
    where
        S: Stream<Item = Result<Vec<u8>>> + Send + Unpin;

    /// Creates a directory at `path`.
    fn mkdir_file(
        &self,
        path: &str,
        clock: &VectorClock,
        writer_device_id: &str,
    ) -> impl Future<Output = Result<Outcome<MkdirResult>>> + Send;

    /// Deletes the file at `path`.
    fn delete_file(
        &self,
        path: &str,
        clock: &VectorClock,
        writer_device_id: &str,
    ) -> impl Future<Output = Result<Outcome<DeleteResult>>> + Send;

    /// Renames `old_path` to `new_path`; `clock` is the clock for `old_path`.
    fn rename_file(
        &self,
        old_path: &str,
        new_path: &str,
        clock: &VectorClock,
        writer_device_id: &str,
    ) -> impl Future<Output = Result<Outcome<RenameResult>>> + Send;
}

/// File entry returned by `list_dir` / `stat`.
#[derive(Clone, Debug, PartialEq)]
pub struct FileEntry {
    pub name: String,
    pub is_dir: bool,
    pub size_bytes: u64,
    pub modified_unix: i64,
}

/// What a mutating operation did.
#[derive(Clone, Debug)]
pub struct Outcome<R> {
    pub result: R,
    /// The host's authoritative clock after the operation.
    pub clock: VectorClock,
    /// Relative path of the preserved conflict copy, if one was made.
    pub conflict_path: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum WriteResult {
    Applied,
    Stale,
    Conflict,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum MkdirResult {
    Applied,
    Stale,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum DeleteResult {
    Deleted,
    Stale,
    Conflict,
    NotFound,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RenameResult {
    Renamed,
    Stale,
    Conflict,
    NotFound,
}

/// Failures a caller may want to tell apart. Implementations return these
/// inside the `anyhow::Error`; anything else is treated as an internal error.
#[derive(Debug)]
pub enum StorageError {
    NotFound(String),
    PermissionDenied(String),
    InvalidArgument(String),
    /// A path component that must be a directory is a file, so nothing can be
    /// created below it (ADR 0016). Nothing is changed.
    ParentIsFile(String),
    /// A directory cannot be deleted while it still has entries. Nothing is changed.
    NotEmpty(String),
}

impl fmt::Display for StorageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StorageError::NotFound(m)
            | StorageError::PermissionDenied(m)
            | StorageError::InvalidArgument(m)
            | StorageError::ParentIsFile(m)
            | StorageError::NotEmpty(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for StorageError {}
