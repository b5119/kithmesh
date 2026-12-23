//! [`Backend`] over Android's Storage Access Framework (ADR 0018).
//!
//! SAF is a Java API, so this crate never calls it directly. It talks to a
//! small [`SafIo`] interface that the Android app implements in Kotlin (and
//! that a directory-backed fake implements in tests). `SafIo` is path-based:
//! paths are relative to the tree the user granted, and the Kotlin side maps
//! them to document ids. It knows nothing about clocks or conflicts, which
//! stay in [`crate::synced::Synced`].
//!
//! Bulk data moves through file descriptors: `open_read` and `open_write`
//! return a [`File`] (the app passes `ParcelFileDescriptor.detachFd()`), so
//! contents never cross JNI as byte arrays.
//!
//! SAF has no atomic replace. A write is staged in a local cache directory and
//! then copied into the document on commit, so a crash mid-copy can leave a
//! partial file, unlike the local backend's rename.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use anyhow::Result;
use tokio::io::AsyncWriteExt;
use tokio_stream::{Stream, StreamExt};

use crate::backend::Backend;
use crate::storage::{FileEntry, StorageError};

/// Why a SAF operation failed, in terms the backend can map to [`StorageError`].
#[derive(Debug)]
pub enum SafError {
    NotFound(String),
    PermissionDenied(String),
    /// The provider does not support the operation (some cannot rename or move).
    Unsupported(String),
    Io(String),
}

impl From<SafError> for anyhow::Error {
    fn from(e: SafError) -> Self {
        match e {
            SafError::NotFound(m) => StorageError::NotFound(m).into(),
            SafError::PermissionDenied(m) => StorageError::PermissionDenied(m).into(),
            SafError::Unsupported(m) => StorageError::InvalidArgument(m).into(),
            SafError::Io(m) => anyhow::anyhow!(m),
        }
    }
}

/// The SAF operations the host needs. Implementations block; the backend runs
/// them on the blocking thread pool. `path` is normalized (no `.`, `..` or
/// empty parts, no leading slash); the empty string is the granted root.
pub trait SafIo: Send + Sync + 'static {
    fn list(&self, path: &str) -> Result<Vec<FileEntry>, SafError>;
    /// `Ok(None)` when nothing is at `path`.
    fn stat(&self, path: &str) -> Result<Option<FileEntry>, SafError>;
    /// Opens an existing file for reading.
    fn open_read(&self, path: &str) -> Result<File, SafError>;
    /// Opens `path` for writing, creating it if missing and truncating it if
    /// present. The parent must exist.
    fn open_write(&self, path: &str) -> Result<File, SafError>;
    fn mkdir(&self, path: &str) -> Result<(), SafError>;
    /// Deletes a file or an empty directory.
    fn delete(&self, path: &str) -> Result<(), SafError>;
    /// Renames or moves; `Unsupported` if the provider cannot.
    fn rename(&self, old: &str, new: &str) -> Result<(), SafError>;
}

/// A fully received write waiting in the local cache directory.
pub struct StagedCache {
    path: PathBuf,
}

impl Drop for StagedCache {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

pub struct SafBackend<I> {
    io: Arc<I>,
    cache_dir: PathBuf,
}

// Not derived: `I` need not be `Clone`, the handle to it is shared.
impl<I> Clone for SafBackend<I> {
    fn clone(&self) -> Self {
        Self {
            io: self.io.clone(),
            cache_dir: self.cache_dir.clone(),
        }
    }
}

/// Normalizes a client path. `..` is refused rather than resolved, so a
/// request can never name anything outside the granted tree.
fn normalize(path: &str) -> Result<String> {
    let mut parts = Vec::new();
    for c in Path::new(path).components() {
        match c {
            Component::Normal(n) => parts.push(n.to_string_lossy().into_owned()),
            Component::RootDir | Component::CurDir => {}
            Component::ParentDir | Component::Prefix(_) => {
                return Err(
                    StorageError::PermissionDenied("path escapes served root".into()).into(),
                )
            }
        }
    }
    Ok(parts.join("/"))
}

fn parent_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(p, _)| p)
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| anyhow::anyhow!("blocking task failed: {e}"))?
}

/// Read up to `length` bytes starting at `offset`.
///
/// Seeks when the descriptor allows it. Some providers hand out pipes or
/// sockets, which cannot seek, so then the bytes before `offset` are read and
/// discarded instead. That costs a read of the whole prefix, but it is correct.
fn read_range(mut file: std::fs::File, offset: u64, length: u64) -> std::io::Result<Vec<u8>> {
    if offset > 0 && file.seek(SeekFrom::Start(offset)).is_err() {
        let skipped = std::io::copy(&mut (&mut file).take(offset), &mut std::io::sink())?;
        if skipped < offset {
            return Ok(Vec::new());
        }
    }
    let mut data = Vec::new();
    file.take(length).read_to_end(&mut data)?;
    Ok(data)
}

impl<I: SafIo> SafBackend<I> {
    /// `cache_dir` holds staged writes; it must exist and be writable.
    pub fn new(io: I, cache_dir: &Path) -> Self {
        Self {
            io: Arc::new(io),
            cache_dir: cache_dir.to_path_buf(),
        }
    }

    /// Fails unless the parent of `path` is an existing directory: `NotFound` if
    /// it is missing, `ParentIsFile` if a file is in the way.
    async fn require_parent(&self, path: &str) -> Result<()> {
        let parent = parent_of(path).to_string();
        let io = self.io.clone();
        match blocking(move || Ok(io.stat(&parent)?)).await? {
            Some(e) if e.is_dir => Ok(()),
            Some(_) => Err(StorageError::ParentIsFile("parent path is a file".into()).into()),
            None => Err(StorageError::NotFound("parent directory not found".into()).into()),
        }
    }
}

impl<I: SafIo> Backend for SafBackend<I> {
    type Staged = StagedCache;

    async fn list(&self, path: &str) -> Result<Vec<FileEntry>> {
        let path = normalize(path)?;
        let io = self.io.clone();
        blocking(move || Ok(io.list(&path)?)).await
    }

    async fn stat(&self, path: &str) -> Result<Option<FileEntry>> {
        let path = normalize(path)?;
        let io = self.io.clone();
        blocking(move || Ok(io.stat(&path)?)).await
    }

    async fn read(&self, path: &str, offset: u64, length: u64) -> Result<Vec<u8>> {
        let path = normalize(path)?;
        let io = self.io.clone();
        blocking(move || {
            let file = io.open_read(&path)?;
            let data = read_range(file, offset, length)
                .map_err(|e| anyhow::anyhow!("read failed: {e}"))?;
            Ok(data)
        })
        .await
    }

    async fn stage<S>(&self, path: &str, mut chunks: S) -> Result<StagedCache>
    where
        S: Stream<Item = Result<Vec<u8>>> + Send + Unpin,
    {
        let path = normalize(path)?;
        if path.is_empty() {
            return Err(StorageError::InvalidArgument("path has no file name".into()).into());
        }
        self.require_parent(&path).await?;
        let staged = StagedCache {
            path: self
                .cache_dir
                .join(format!(".nexus-stage-{}", uuid::Uuid::new_v4())),
        };
        let mut f = tokio::fs::File::create(&staged.path)
            .await
            .map_err(|e| anyhow::anyhow!("create staging file failed: {e}"))?;
        while let Some(chunk) = chunks.next().await {
            f.write_all(&chunk?)
                .await
                .map_err(|e| anyhow::anyhow!("write staging file failed: {e}"))?;
        }
        f.flush()
            .await
            .map_err(|e| anyhow::anyhow!("flush staging file failed: {e}"))?;
        Ok(staged)
    }

    async fn commit(&self, staged: StagedCache, path: &str) -> Result<()> {
        let path = normalize(path)?;
        self.require_parent(&path).await?;
        let io = self.io.clone();
        blocking(move || {
            let mut src =
                File::open(&staged.path).map_err(|e| anyhow::anyhow!("open staged data: {e}"))?;
            let mut out = io.open_write(&path)?;
            std::io::copy(&mut src, &mut out)
                .map_err(|e| anyhow::anyhow!("copy into document failed: {e}"))?;
            Ok(())
        })
        .await
    }

    async fn create_dir(&self, path: &str) -> Result<()> {
        let path = normalize(path)?;
        self.require_parent(&path).await?;
        let io = self.io.clone();
        blocking(move || Ok(io.mkdir(&path)?)).await
    }

    async fn create_dir_all(&self, path: &str) -> Result<()> {
        let path = normalize(path)?;
        let io = self.io.clone();
        blocking(move || {
            let mut built = String::new();
            for part in path.split('/').filter(|p| !p.is_empty()) {
                if !built.is_empty() {
                    built.push('/');
                }
                built.push_str(part);
                if io.stat(&built)?.is_none() {
                    io.mkdir(&built)?;
                }
            }
            Ok(())
        })
        .await
    }

    async fn remove_file(&self, path: &str) -> Result<()> {
        let path = normalize(path)?;
        let io = self.io.clone();
        blocking(move || Ok(io.delete(&path)?)).await
    }

    async fn rename(&self, old: &str, new: &str) -> Result<()> {
        let (old, new) = (normalize(old)?, normalize(new)?);
        self.require_parent(&new).await?;
        let io = self.io.clone();
        blocking(move || Ok(io.rename(&old, &new)?)).await
    }
}

/// A [`SafIo`] over a plain directory, for tests. Behaves like a provider
/// would: path-based, descriptors for data, nothing outside the root.
#[cfg(test)]
pub(crate) mod fake {
    use super::*;

    pub struct DirSaf {
        root: PathBuf,
    }

    impl DirSaf {
        pub fn new(root: &Path) -> Self {
            Self {
                root: root.to_path_buf(),
            }
        }

        fn at(&self, path: &str) -> PathBuf {
            self.root.join(path)
        }
    }

    fn map(e: std::io::Error) -> SafError {
        match e.kind() {
            std::io::ErrorKind::NotFound => SafError::NotFound(e.to_string()),
            _ => SafError::Io(e.to_string()),
        }
    }

    fn entry(name: String, m: &std::fs::Metadata) -> FileEntry {
        FileEntry {
            name,
            is_dir: m.is_dir(),
            size_bytes: m.len(),
            modified_unix: m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0),
        }
    }

    impl SafIo for DirSaf {
        fn list(&self, path: &str) -> Result<Vec<FileEntry>, SafError> {
            let mut out = Vec::new();
            for e in std::fs::read_dir(self.at(path)).map_err(map)? {
                let e = e.map_err(map)?;
                let m = e.metadata().map_err(map)?;
                out.push(entry(e.file_name().to_string_lossy().into_owned(), &m));
            }
            Ok(out)
        }

        fn stat(&self, path: &str) -> Result<Option<FileEntry>, SafError> {
            match std::fs::metadata(self.at(path)) {
                Ok(m) => {
                    let name = path.rsplit('/').next().unwrap_or("").to_string();
                    Ok(Some(entry(name, &m)))
                }
                // A path below a file is "not there", as a provider reports it.
                Err(e)
                    if e.kind() == std::io::ErrorKind::NotFound || e.raw_os_error() == Some(20) =>
                {
                    Ok(None)
                }
                Err(e) => Err(map(e)),
            }
        }

        fn open_read(&self, path: &str) -> Result<File, SafError> {
            File::open(self.at(path)).map_err(map)
        }

        fn open_write(&self, path: &str) -> Result<File, SafError> {
            File::create(self.at(path)).map_err(map)
        }

        fn mkdir(&self, path: &str) -> Result<(), SafError> {
            std::fs::create_dir(self.at(path)).map_err(map)
        }

        fn delete(&self, path: &str) -> Result<(), SafError> {
            let p = self.at(path);
            if p.is_dir() {
                std::fs::remove_dir(p).map_err(map)
            } else {
                std::fs::remove_file(p).map_err(map)
            }
        }

        fn rename(&self, old: &str, new: &str) -> Result<(), SafError> {
            std::fs::rename(self.at(old), self.at(new)).map_err(map)
        }
    }
}

#[cfg(test)]
mod read_range_tests {
    use super::read_range;
    use std::fs::File;
    use std::io::Write;
    use std::os::unix::net::UnixStream;

    /// A descriptor that cannot seek, like a pipe handed out by a provider.
    fn unseekable(data: &[u8]) -> File {
        let (mut tx, rx) = UnixStream::pair().unwrap();
        tx.write_all(data).unwrap();
        drop(tx);
        File::from(std::os::fd::OwnedFd::from(rx))
    }

    #[test]
    fn unseekable_descriptor_reads_from_the_start() {
        let out = read_range(unseekable(b"0123456789"), 0, 4).unwrap();
        assert_eq!(out, b"0123");
    }

    #[test]
    fn unseekable_descriptor_skips_to_the_offset() {
        let out = read_range(unseekable(b"0123456789"), 3, 4).unwrap();
        assert_eq!(out, b"3456");
    }

    #[test]
    fn unseekable_descriptor_offset_past_the_end_is_empty() {
        let out = read_range(unseekable(b"0123"), 50, 4).unwrap();
        assert!(out.is_empty());
    }

    #[test]
    fn seekable_file_still_seeks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        std::fs::write(&path, b"0123456789").unwrap();
        let out = read_range(File::open(&path).unwrap(), 6, 100).unwrap();
        assert_eq!(out, b"6789");
    }
}
