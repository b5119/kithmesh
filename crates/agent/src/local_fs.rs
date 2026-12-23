//! [`Backend`] for a directory on the local disk.
//!
//! This is the path confinement and file I/O that used to live inside the
//! gRPC handlers. Escapes (`..`, symlinks pointing out of the root) are
//! rejected before anything is touched.

use std::path::{Path, PathBuf};

use anyhow::Result;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio_stream::{Stream, StreamExt};

use crate::backend::Backend;
use crate::storage::{FileEntry, StorageError};

/// A staged write: a temp file next to its destination, deleted on drop
/// unless it was committed.
pub struct StagedFile {
    path: PathBuf,
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        // After a successful rename the temp name no longer exists, so this
        // is a no-op; after an error it removes the partial file.
        let _ = std::fs::remove_file(&self.path);
    }
}

#[derive(Clone)]
pub struct LocalFs {
    root: PathBuf,
}

fn io(context: &str, e: std::io::Error) -> anyhow::Error {
    match e.kind() {
        std::io::ErrorKind::NotFound => StorageError::NotFound(format!("{context}: {e}")).into(),
        _ => anyhow::anyhow!("{context}: {e}"),
    }
}

fn entry_of(name: String, meta: &std::fs::Metadata) -> FileEntry {
    FileEntry {
        name,
        is_dir: meta.is_dir(),
        size_bytes: meta.len(),
        modified_unix: meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0),
    }
}

impl LocalFs {
    /// `root` is canonicalized so confinement compares canonical paths.
    pub fn new(root: &Path) -> std::io::Result<Self> {
        Ok(Self {
            root: root.canonicalize()?,
        })
    }

    /// Resolves an existing path, rejecting `../..` traversal and symlink
    /// escapes: `canonicalize()` resolves both before the prefix check, and
    /// `Path::starts_with` matches whole components, so `/srv/share-evil` is
    /// not under `/srv/share`.
    ///
    /// Residual gap (LAN-trust): a symlink swapped in between this check and
    /// the later open could still be followed; closing it needs `openat2`.
    fn resolve(&self, requested: &str) -> Result<PathBuf> {
        let candidate = self.root.join(requested.trim_start_matches('/'));
        let canonical = candidate
            .canonicalize()
            .map_err(|_| StorageError::NotFound("path not found".into()))?;
        if !canonical.starts_with(&self.root) {
            return Err(StorageError::PermissionDenied("path escapes served root".into()).into());
        }
        Ok(canonical)
    }

    /// Like [`Self::resolve`] for a path that may not exist yet: the parent
    /// is canonicalized and checked, and the leaf name is re-attached without
    /// being followed.
    fn resolve_for_write(&self, requested: &str) -> Result<PathBuf> {
        let candidate = self.root.join(requested.trim_start_matches('/'));
        let parent = candidate
            .parent()
            .ok_or_else(|| StorageError::InvalidArgument("path has no parent".into()))?;
        let parent_canon = parent
            .canonicalize()
            .map_err(|_| StorageError::NotFound("parent directory not found".into()))?;
        if !parent_canon.starts_with(&self.root) {
            return Err(StorageError::PermissionDenied("path escapes served root".into()).into());
        }
        if parent_canon.is_file() {
            return Err(StorageError::ParentIsFile("parent path is a file".into()).into());
        }
        let file_name = candidate
            .file_name()
            .ok_or_else(|| StorageError::InvalidArgument("path has no file name".into()))?;
        Ok(parent_canon.join(file_name))
    }
}

impl Backend for LocalFs {
    type Staged = StagedFile;

    async fn list(&self, path: &str) -> Result<Vec<FileEntry>> {
        let dir = self.resolve(path)?;
        let mut entries = Vec::new();
        let mut read_dir = tokio::fs::read_dir(&dir)
            .await
            .map_err(|e| io("read_dir failed", e))?;
        while let Some(entry) = read_dir
            .next_entry()
            .await
            .map_err(|e| io("next_entry failed", e))?
        {
            let meta = entry
                .metadata()
                .await
                .map_err(|e| io("metadata failed", e))?;
            entries.push(entry_of(
                entry.file_name().to_string_lossy().into_owned(),
                &meta,
            ));
        }
        Ok(entries)
    }

    async fn stat(&self, path: &str) -> Result<Option<FileEntry>> {
        let resolved = match self.resolve(path) {
            Ok(p) => p,
            Err(e) => match e.downcast_ref::<StorageError>() {
                Some(StorageError::NotFound(_)) => return Ok(None),
                _ => return Err(e),
            },
        };
        let meta = tokio::fs::metadata(&resolved)
            .await
            .map_err(|e| io("metadata failed", e))?;
        let name = Path::new(path)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        Ok(Some(entry_of(name, &meta)))
    }

    async fn read(&self, path: &str, offset: u64, length: u64) -> Result<Vec<u8>> {
        let resolved = self.resolve(path)?;
        let mut file = tokio::fs::File::open(&resolved)
            .await
            .map_err(|e| io("open failed", e))?;
        file.seek(std::io::SeekFrom::Start(offset))
            .await
            .map_err(|e| io("seek failed", e))?;
        let mut data = Vec::new();
        file.take(length)
            .read_to_end(&mut data)
            .await
            .map_err(|e| io("read failed", e))?;
        Ok(data)
    }

    async fn stage<S>(&self, path: &str, mut chunks: S) -> Result<StagedFile>
    where
        S: Stream<Item = Result<Vec<u8>>> + Send + Unpin,
    {
        let dest = self.resolve_for_write(path)?;
        let parent = dest.parent().unwrap_or(&self.root);
        // A UUID keeps concurrent writes to the same path from colliding.
        let staged = StagedFile {
            path: parent.join(format!(".nexus-write-{}", uuid::Uuid::new_v4())),
        };
        let mut f = tokio::fs::File::create(&staged.path)
            .await
            .map_err(|e| io("create temp file failed", e))?;
        while let Some(chunk) = chunks.next().await {
            f.write_all(&chunk?)
                .await
                .map_err(|e| io("write temp file failed", e))?;
        }
        f.sync_all()
            .await
            .map_err(|e| io("sync temp file failed", e))?;
        Ok(staged)
    }

    async fn commit(&self, staged: StagedFile, path: &str) -> Result<()> {
        let dest = self.resolve_for_write(path)?;
        tokio::fs::rename(&staged.path, &dest)
            .await
            .map_err(|e| io("final rename failed", e))
    }

    async fn create_dir(&self, path: &str) -> Result<()> {
        let dest = self.resolve_for_write(path)?;
        tokio::fs::create_dir(&dest)
            .await
            .map_err(|e| io("mkdir failed", e))
    }

    async fn create_dir_all(&self, path: &str) -> Result<()> {
        let rel = Path::new(path.trim_start_matches('/'));
        if rel
            .components()
            .any(|c| !matches!(c, std::path::Component::Normal(_)))
        {
            return Err(StorageError::InvalidArgument("unsupported path".into()).into());
        }
        let target = self.root.join(rel);
        tokio::fs::create_dir_all(&target).await.map_err(|e| {
            // A file sitting where a directory is needed.
            if target
                .ancestors()
                .any(|a| a.starts_with(&self.root) && a.is_file())
            {
                StorageError::ParentIsFile("parent path is a file".into()).into()
            } else {
                io("recreating parent directory", e)
            }
        })
    }

    async fn remove_file(&self, path: &str) -> Result<()> {
        let resolved = self.resolve(path)?;
        // A file, or an empty directory (the caller has checked it is empty).
        let is_dir = tokio::fs::symlink_metadata(&resolved)
            .await
            .map_err(|e| io("delete failed", e))?
            .is_dir();
        if is_dir {
            tokio::fs::remove_dir(&resolved).await
        } else {
            tokio::fs::remove_file(&resolved).await
        }
        .map_err(|e| io("delete failed", e))
    }

    async fn rename(&self, old: &str, new: &str) -> Result<()> {
        let from = self.resolve(old)?;
        let to = self.resolve_for_write(new)?;
        tokio::fs::rename(&from, &to)
            .await
            .map_err(|e| io("rename failed", e))
    }
}
