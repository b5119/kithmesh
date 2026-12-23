//! Nexus's conflict rules on top of any [`Backend`] (ADR 0005–0011, 0016, 0018).
//!
//! [`Synced`] owns the per-file vector clocks, the tombstones for deleted
//! files, and the lock that makes compare-then-apply atomic. It decides what a
//! write, delete, rename or mkdir means given the clocks, and asks the
//! backend only for plain file operations. A local directory and an Android
//! SAF tree therefore resolve conflicts the same way.

use std::path::Path;
use std::sync::Arc;

use anyhow::{anyhow, Result};
use nexus_common::{ClockOrder, ClockStore, TombstoneStore};
use tokio_stream::Stream;

use crate::backend::Backend;
use crate::storage::{
    DeleteResult, FileEntry, MkdirResult, Outcome, RenameResult, Storage, StorageError,
    VectorClock, WriteResult,
};

/// Replaces anything that is not alphanumeric, `-` or `_` so a writer id is
/// safe inside a conflict-copy file name.
fn sanitize_device_id(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn writer_name(raw: &str) -> String {
    if raw.is_empty() {
        "unknown".to_string()
    } else {
        sanitize_device_id(raw)
    }
}

/// Normalizes a client path to the relative key used in the clock store
/// (leading slashes trimmed; "/" maps to "").
fn clock_key(requested: &str) -> String {
    requested.trim_start_matches('/').to_string()
}

fn conflict_name(key: &str, writer: &str) -> String {
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("{key}.conflict-{writer}-{ts}")
}

fn invalid(msg: &str) -> anyhow::Error {
    StorageError::InvalidArgument(msg.into()).into()
}

fn persist<T, E: std::fmt::Display>(r: std::result::Result<T, E>, what: &str) -> Result<T> {
    r.map_err(|e| anyhow!("{what} failed: {e}"))
}

fn is_kind(e: &anyhow::Error, f: impl Fn(&StorageError) -> bool) -> bool {
    e.downcast_ref::<StorageError>().is_some_and(f)
}

pub struct Synced<B> {
    backend: B,
    /// Per-file vector clocks for LIVE files (path -> clock).
    pub(crate) clocks: Arc<ClockStore>,
    /// Tombstones for DELETED files (path -> the clock at delete time). A path
    /// lives in exactly one of `clocks` (live) or `tombstones` (deleted); this
    /// is what lets a later concurrent edit be detected instead of silently
    /// resurrecting the file (ADR 0008).
    pub(crate) tombstones: Arc<TombstoneStore>,
    /// Serializes the read-compare-apply critical section so two concurrent
    /// operations can't interleave and corrupt a conflict decision. Coarse (one
    /// mutating op at a time, any path) but correct; see ADR 0005.
    write_lock: Arc<tokio::sync::Mutex<()>>,
}

impl<B: Backend> Synced<B> {
    pub fn new(
        backend: B,
        clocks: Arc<ClockStore>,
        tombstones: Arc<TombstoneStore>,
        write_lock: Arc<tokio::sync::Mutex<()>>,
    ) -> Self {
        Self {
            backend,
            clocks,
            tombstones,
            write_lock,
        }
    }

    /// Keeps the clock and tombstone stores in `state_dir`.
    // Used through the library and in tests; the binary compiles this module
    // separately and builds its stores in `host::run`.
    #[allow(dead_code)]
    pub fn open(backend: B, state_dir: &Path) -> std::io::Result<Self> {
        Ok(Self::new(
            backend,
            Arc::new(ClockStore::open(state_dir.join("clocks.json"))?),
            Arc::new(TombstoneStore::open(state_dir.join("tombstones.json"))?),
            Arc::new(tokio::sync::Mutex::new(())),
        ))
    }

    /// If the parent directory was tombstoned, recreate it before writing into
    /// it (ADR 0016, write-into-deleted-directory).
    async fn ensure_parent_not_tombstoned(&self, path: &str) -> Result<()> {
        if let Some(parent) = Path::new(path).parent() {
            let parent_key = clock_key(&parent.to_string_lossy());
            if !self.tombstones.get(&parent_key).0.is_empty() {
                self.backend.create_dir_all(&parent_key).await?;
            }
        }
        Ok(())
    }
}

impl<B: Backend> Storage for Synced<B> {
    async fn list_dir(&self, path: &str) -> Result<Vec<FileEntry>> {
        self.backend.list(path).await
    }

    async fn stat(&self, path: &str) -> Result<Option<(FileEntry, VectorClock)>> {
        match self.backend.stat(path).await {
            // Include the file's current clock so a reading client can sync
            // its knowledge before editing (ADR 0007).
            Ok(Some(entry)) => Ok(Some((entry, self.clocks.get(&clock_key(path))))),
            Ok(None) => Ok(None),
            // stat has always reported an escaping path as "not found".
            Err(e) if is_kind(&e, |k| matches!(k, StorageError::PermissionDenied(_))) => Ok(None),
            Err(e) => Err(e),
        }
    }

    async fn read_file(&self, path: &str, offset: u64, length: u64) -> Result<Vec<u8>> {
        self.backend.read(path, offset, length).await
    }

    async fn write_file(
        &self,
        path: &str,
        data: &[u8],
        clock: &VectorClock,
        writer_device_id: &str,
    ) -> Result<Outcome<WriteResult>> {
        self.write_file_stream(
            path,
            tokio_stream::once(Ok(data.to_vec())),
            clock,
            writer_device_id,
        )
        .await
    }

    async fn write_file_stream<S>(
        &self,
        path: &str,
        chunks: S,
        clock: &VectorClock,
        writer_device_id: &str,
    ) -> Result<Outcome<WriteResult>>
    where
        S: Stream<Item = Result<Vec<u8>>> + Send + Unpin,
    {
        let incoming = clock;
        let writer = writer_name(writer_device_id);
        let key = clock_key(path);
        if key.is_empty() {
            return Err(invalid("cannot write the root path"));
        }
        self.ensure_parent_not_tombstoned(path).await?;

        // Receive the data before taking the lock, so a slow upload does not
        // block other operations. The staged data is discarded on drop.
        let staged = self.backend.stage(path, chunks).await?;

        let _guard = self.write_lock.lock().await;

        // A deleted path: the write either resurrects it (the writer had seen
        // the delete) or is a delete-vs-edit conflict. Either way the
        // data-preserving outcome is to KEEP the edited file (ADR 0008).
        let tombstone = self.tombstones.get(&key);
        if !tombstone.0.is_empty() {
            let order = incoming.compare(&tombstone);
            if matches!(order, ClockOrder::DominatedBy) {
                tracing::warn!(%path, "ignoring stale write to a deleted file (the delete is newer)");
                return Ok(Outcome {
                    result: WriteResult::Stale,
                    clock: tombstone,
                    conflict_path: None,
                });
            }
            let is_conflict = matches!(order, ClockOrder::Concurrent);
            self.backend.commit(staged, &key).await?;
            let merged = tombstone.merge(incoming);
            persist(self.tombstones.remove(&key), "clearing tombstone")?;
            persist(self.clocks.put(&key, merged.clone()), "persisting clock")?;
            if is_conflict {
                tracing::warn!(%path, "delete-vs-edit conflict — kept the edited file (data preserved)");
            }
            return Ok(Outcome {
                result: if is_conflict {
                    WriteResult::Conflict
                } else {
                    WriteResult::Applied
                },
                clock: merged,
                conflict_path: None,
            });
        }

        let stored = self.clocks.get(&key);
        match incoming.compare(&stored) {
            // Newer-or-equal, unambiguous (also covers a brand-new file, whose
            // stored clock is empty): write through.
            ClockOrder::Dominates | ClockOrder::Equal => {
                self.backend.commit(staged, &key).await?;
                let merged = stored.merge(incoming);
                persist(self.clocks.put(&key, merged.clone()), "persisting clock")?;
                Ok(Outcome {
                    result: WriteResult::Applied,
                    clock: merged,
                    conflict_path: None,
                })
            }
            // The host already holds a dominating version; don't clobber it.
            ClockOrder::DominatedBy => {
                tracing::warn!(%path, "ignoring stale write (host has a newer version)");
                Ok(Outcome {
                    result: WriteResult::Stale,
                    clock: stored,
                    conflict_path: None,
                })
            }
            // Genuine conflict: keep both. The original is left untouched and
            // the incoming version goes to a sibling.
            ClockOrder::Concurrent => {
                let conflict_rel = conflict_name(&key, &writer);
                self.backend.commit(staged, &conflict_rel).await?;
                // The copy keeps the incoming clock; the original's stored
                // clock is deliberately left as-is.
                persist(
                    self.clocks.put(&conflict_rel, incoming.clone()),
                    "persisting clock",
                )?;
                tracing::warn!(
                    %path,
                    conflict = %conflict_rel,
                    "concurrent edit detected — kept both versions (original untouched)"
                );
                Ok(Outcome {
                    result: WriteResult::Conflict,
                    clock: stored,
                    conflict_path: Some(conflict_rel),
                })
            }
        }
    }

    async fn mkdir_file(
        &self,
        path: &str,
        clock: &VectorClock,
        writer_device_id: &str,
    ) -> Result<Outcome<MkdirResult>> {
        let key = clock_key(path);
        if key.is_empty() {
            return Err(invalid("cannot mkdir the root path"));
        }
        let incoming = clock.clone();
        let writer = writer_name(writer_device_id);

        let _guard = self.write_lock.lock().await;

        let existing = self.backend.stat(path).await?;
        let done = |result, clock, conflict_path| Outcome {
            result,
            clock,
            conflict_path,
        };

        match existing {
            // A file is in the way: check the clock, then move it aside.
            Some(e) if !e.is_dir => {
                let stored = self.clocks.get(&key);
                if !stored.0.is_empty() && incoming.compare(&stored) == ClockOrder::DominatedBy {
                    tracing::warn!(%path, "ignoring stale mkdir (file-in-the-way)");
                    return Ok(done(MkdirResult::Stale, stored, None));
                }
                let conflict_rel = conflict_name(&key, &writer);
                self.backend.rename(path, &conflict_rel).await?;
                // Move the clock entry; one journal append.
                self.clocks.rekey_subtree(&key, &conflict_rel).ok();
                self.backend.create_dir(path).await?;
                persist(self.clocks.put(&key, incoming), "persisting clock")?;
                Ok(done(
                    MkdirResult::Applied,
                    self.clocks.get(&key),
                    Some(conflict_rel),
                ))
            }
            // A directory already exists: check for a concurrent mkdir.
            Some(_) => {
                let stored = self.clocks.get(&key);
                if stored.0.is_empty() {
                    // No clock entry: the first mkdir is shadowed by an
                    // existing directory. Record the clock and succeed.
                    persist(self.clocks.put(&key, incoming), "persisting clock")?;
                    return Ok(done(MkdirResult::Applied, self.clocks.get(&key), None));
                }
                match incoming.compare(&stored) {
                    ClockOrder::Dominates | ClockOrder::Equal => {
                        persist(self.clocks.put(&key, incoming), "persisting clock")?;
                        Ok(done(MkdirResult::Applied, self.clocks.get(&key), None))
                    }
                    ClockOrder::DominatedBy => {
                        tracing::warn!(%path, "ignoring stale mkdir");
                        Ok(done(MkdirResult::Stale, stored, None))
                    }
                    ClockOrder::Concurrent => {
                        // Both devices created the same directory. A directory
                        // has no content of its own, so there is nothing to
                        // keep apart: merge the two creations and leave the
                        // contents where they are. (Moving it aside would split
                        // trees that were built concurrently below it, ADR 0016.)
                        let merged = stored.merge(&incoming);
                        persist(self.clocks.put(&key, merged), "persisting clock")?;
                        tracing::info!(%path, "concurrent mkdir merged into one directory");
                        Ok(done(MkdirResult::Applied, self.clocks.get(&key), None))
                    }
                }
            }
            // Nothing there: check the tombstone before a fresh mkdir.
            None => {
                let tombstone = self.tombstones.get(&key);
                if !tombstone.0.is_empty()
                    && incoming.compare(&tombstone) == ClockOrder::DominatedBy
                {
                    tracing::warn!(%path, "ignoring stale mkdir (parent tombstoned)");
                    return Ok(done(MkdirResult::Stale, incoming, None));
                }
                self.backend.create_dir(path).await?;
                persist(self.clocks.put(&key, incoming), "persisting clock")?;
                Ok(done(MkdirResult::Applied, self.clocks.get(&key), None))
            }
        }
    }

    async fn delete_file(
        &self,
        path: &str,
        clock: &VectorClock,
        _writer_device_id: &str,
    ) -> Result<Outcome<DeleteResult>> {
        let key = clock_key(path);
        if key.is_empty() {
            return Err(invalid("cannot delete the root path"));
        }
        let incoming = clock;

        let _guard = self.write_lock.lock().await;

        // Already deleted: idempotent, just advance the tombstone clock.
        let tombstone = self.tombstones.get(&key);
        if !tombstone.0.is_empty() {
            let merged = tombstone.merge(incoming);
            persist(
                self.tombstones.put(&key, merged.clone()),
                "persisting tombstone",
            )?;
            return Ok(Outcome {
                result: DeleteResult::Deleted,
                clock: merged,
                conflict_path: None,
            });
        }

        let stored = self.clocks.get(&key);

        // The file must exist to delete it. A real rejection (such as a
        // path-escape attempt) is propagated, not masked as NOT_FOUND.
        let Some(target) = self.backend.stat(path).await? else {
            return Ok(Outcome {
                result: DeleteResult::NotFound,
                clock: stored,
                conflict_path: None,
            });
        };
        // A directory goes only when it is empty, as with rmdir(2); a tree is
        // removed from the bottom up so every file's own delete is checked.
        if target.is_dir && !self.backend.list(path).await?.is_empty() {
            return Err(StorageError::NotEmpty(format!("directory not empty: {path}")).into());
        }

        match incoming.compare(&stored) {
            // Deleter saw the latest (or the file was untracked): delete + tombstone.
            ClockOrder::Dominates | ClockOrder::Equal => {
                self.backend.remove_file(path).await?;
                let merged = stored.merge(incoming);
                // Persist the tombstone BEFORE clearing the live clock: if the
                // second op fails the path is in both stores, and every
                // handler checks tombstones first, so it degrades to "deleted".
                persist(
                    self.tombstones.put(&key, merged.clone()),
                    "persisting tombstone",
                )?;
                persist(self.clocks.remove(&key), "clearing clock")?;
                Ok(Outcome {
                    result: DeleteResult::Deleted,
                    clock: merged,
                    conflict_path: None,
                })
            }
            // Stale delete: the file has edits the deleter never saw. Keep it.
            ClockOrder::DominatedBy => {
                tracing::warn!(%path, "ignoring stale delete (file has a newer version)");
                Ok(Outcome {
                    result: DeleteResult::Stale,
                    clock: stored,
                    conflict_path: None,
                })
            }
            // Concurrent delete-vs-edit: keep the file (the edit wins; ADR 0008).
            ClockOrder::Concurrent => {
                tracing::warn!(%path, "delete-vs-edit conflict — keeping the file (concurrent edit preserved)");
                Ok(Outcome {
                    result: DeleteResult::Conflict,
                    clock: stored,
                    conflict_path: None,
                })
            }
        }
    }

    async fn rename_file(
        &self,
        old_path: &str,
        new_path: &str,
        clock: &VectorClock,
        _writer_device_id: &str,
    ) -> Result<Outcome<RenameResult>> {
        let old_key = clock_key(old_path);
        let new_key = clock_key(new_path);
        if old_key.is_empty() || new_key.is_empty() {
            return Err(invalid("cannot rename root path"));
        }
        let incoming = clock;

        // A directory cannot be moved into itself.
        if new_key.starts_with(&format!("{old_key}/")) {
            return Err(invalid("cannot move a directory into itself"));
        }

        let _guard = self.write_lock.lock().await;

        // old_path was deleted.
        let old_tombstone = self.tombstones.get(&old_key);
        if !old_tombstone.0.is_empty() {
            if matches!(incoming.compare(&old_tombstone), ClockOrder::DominatedBy) {
                tracing::warn!(%old_path, "ignoring stale rename of a deleted file");
                return Ok(Outcome {
                    result: RenameResult::Stale,
                    clock: old_tombstone,
                    conflict_path: None,
                });
            }
            let is_conflict = matches!(incoming.compare(&old_tombstone), ClockOrder::Concurrent);
            // Can't rename from a deleted path: "resurrect" an empty file at
            // the new path (mirrors delete-vs-edit handling in writes).
            let staged = self
                .backend
                .stage(new_path, tokio_stream::empty::<Result<Vec<u8>>>())
                .await?;
            self.backend.commit(staged, &new_key).await?;
            let merged = old_tombstone.merge(incoming);
            persist(self.tombstones.remove(&old_key), "clearing tombstone")?;
            let _ = self.tombstones.remove(&new_key);
            persist(
                self.clocks.put(&new_key, merged.clone()),
                "persisting clock",
            )?;
            if is_conflict {
                tracing::warn!(%old_path, %new_path,
                    "delete-vs-rename conflict — file resurrected at new path");
            }
            return Ok(Outcome {
                result: if is_conflict {
                    RenameResult::Conflict
                } else {
                    RenameResult::Renamed
                },
                clock: merged,
                conflict_path: None,
            });
        }

        let old_stored = self.clocks.get(&old_key);

        let old_entry = match self.backend.stat(old_path).await? {
            Some(e) => e,
            None => {
                return Ok(Outcome {
                    result: RenameResult::NotFound,
                    clock: old_stored,
                    conflict_path: None,
                });
            }
        };

        match incoming.compare(&old_stored) {
            // A concurrent rename-vs-edit has open semantics (issue #26, ADR
            // 0009): proceed with the rename; the concurrent edit surfaces as
            // a write to a now-missing path.
            order @ (ClockOrder::Dominates | ClockOrder::Equal | ClockOrder::Concurrent) => {
                self.backend.rename(old_path, new_path).await?;
                let merged = old_stored.merge(incoming);
                if old_entry.is_dir {
                    // The files below the directory moved with it, so their
                    // clocks and tombstones must follow. Left behind, a later
                    // write to a moved file would look like a first write and
                    // silently overwrite a concurrent edit.
                    persist(
                        self.clocks.rekey_subtree(&old_key, &new_key),
                        "moving clocks with the directory",
                    )?;
                    persist(
                        self.tombstones.rekey_subtree(&old_key, &new_key),
                        "moving tombstones with the directory",
                    )?;
                }
                persist(self.clocks.remove(&old_key), "removing old clock")?;
                let _ = self.tombstones.remove(&new_key);
                persist(
                    self.clocks.put(&new_key, merged.clone()),
                    "persisting clock",
                )?;
                if matches!(order, ClockOrder::Concurrent) {
                    tracing::warn!(
                        %old_path,
                        %new_path,
                        "rename-vs-edit edge case — rename applied, concurrent edits at old_path \
                         will resolve via the normal write path (ADR 0009)"
                    );
                }
                Ok(Outcome {
                    result: RenameResult::Renamed,
                    clock: merged,
                    conflict_path: None,
                })
            }
            ClockOrder::DominatedBy => {
                tracing::warn!(%old_path, "ignoring stale rename (old path has newer edits)");
                Ok(Outcome {
                    result: RenameResult::Stale,
                    clock: old_stored,
                    conflict_path: None,
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::local_fs::LocalFs;
    use crate::saf_backend::{fake::DirSaf, SafBackend};

    fn local(root: &std::path::Path, state: &std::path::Path) -> impl Storage {
        Synced::open(LocalFs::new(root).unwrap(), state).unwrap()
    }

    fn saf(root: &std::path::Path, state: &std::path::Path) -> impl Storage {
        let cache = state.join("cache");
        std::fs::create_dir(&cache).unwrap();
        Synced::open(SafBackend::new(DirSaf::new(root), &cache), state).unwrap()
    }

    /// The same behavioural tests run against every backend, so the Nexus
    /// rules cannot differ between a local directory and an Android tree.
    macro_rules! conformance {
        ($name:ident, $make:ident) => {
            mod $name {
                use super::*;

                fn host(dir: &std::path::Path) -> impl Storage {
                    let root = dir.join("root");
                    std::fs::create_dir(&root).unwrap();
                    $make(&root, dir)
                }

                fn clock(device: &str, n: u64) -> VectorClock {
                    VectorClock([(device.to_string(), n)].into_iter().collect())
                }

                #[tokio::test]
                async fn write_list_stat_and_ranged_read() {
                    let dir = tempfile::tempdir().unwrap();
                    let s = host(dir.path());
                    let made = s.mkdir_file("/d", &clock("a", 1), "a").await.unwrap();
                    assert_eq!(made.result, MkdirResult::Applied);
                    // Larger than one 64 KiB chunk, so the read has to reassemble.
                    let data: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
                    let wrote = s
                        .write_file("/d/f", &data, &clock("a", 1), "a")
                        .await
                        .unwrap();
                    assert_eq!(wrote.result, WriteResult::Applied);

                    let list = s.list_dir("/d").await.unwrap();
                    assert_eq!(list.len(), 1);
                    assert_eq!(list[0].name, "f");

                    let (found, stored) = s.stat("/d/f").await.unwrap().unwrap();
                    assert_eq!(found.size_bytes, data.len() as u64);
                    assert_eq!(stored.0, clock("a", 1).0);

                    let part = s.read_file("/d/f", 65_000, 70_000).await.unwrap();
                    assert_eq!(part, data[65_000..135_000]);
                }

                #[tokio::test]
                async fn concurrent_write_keeps_both() {
                    let dir = tempfile::tempdir().unwrap();
                    let s = host(dir.path());
                    s.write_file("f", b"one", &clock("a", 1), "a")
                        .await
                        .unwrap();
                    let second = s
                        .write_file("f", b"two", &clock("b", 1), "b")
                        .await
                        .unwrap();
                    assert_eq!(second.result, WriteResult::Conflict);
                    let copy = second.conflict_path.unwrap();
                    assert_eq!(s.read_file("f", 0, 100).await.unwrap(), b"one");
                    assert_eq!(s.read_file(&copy, 0, 100).await.unwrap(), b"two");
                }

                #[tokio::test]
                async fn rename_then_delete() {
                    let dir = tempfile::tempdir().unwrap();
                    let s = host(dir.path());
                    s.write_file("a", b"x", &clock("a", 1), "a").await.unwrap();
                    let renamed = s.rename_file("a", "b", &clock("a", 2), "a").await.unwrap();
                    assert_eq!(renamed.result, RenameResult::Renamed);
                    assert!(s.stat("a").await.unwrap().is_none());
                    let deleted = s.delete_file("b", &clock("a", 3), "a").await.unwrap();
                    assert_eq!(deleted.result, DeleteResult::Deleted);
                    assert!(s.stat("b").await.unwrap().is_none());
                }

                #[tokio::test]
                async fn streamed_write_matches_content() {
                    let dir = tempfile::tempdir().unwrap();
                    let s = host(dir.path());
                    let parts: Vec<Result<Vec<u8>>> =
                        vec![Ok(b"hel".to_vec()), Ok(Vec::new()), Ok(b"lo".to_vec())];
                    let out = s
                        .write_file_stream("f", tokio_stream::iter(parts), &clock("a", 1), "a")
                        .await
                        .unwrap();
                    assert_eq!(out.result, WriteResult::Applied);
                    assert_eq!(s.read_file("f", 0, 10).await.unwrap(), b"hello");
                    let empty = s
                        .write_file_stream("e", tokio_stream::iter(Vec::new()), &clock("a", 1), "a")
                        .await
                        .unwrap();
                    assert_eq!(empty.result, WriteResult::Applied);
                    assert_eq!(s.stat("e").await.unwrap().unwrap().0.size_bytes, 0);
                }

                #[tokio::test]
                async fn renamed_directory_keeps_the_clocks_of_its_files() {
                    let dir = tempfile::tempdir().unwrap();
                    let s = host(dir.path());
                    s.mkdir_file("d", &clock("a", 1), "a").await.unwrap();
                    s.write_file("d/f", b"mine", &clock("a", 1), "a")
                        .await
                        .unwrap();

                    let moved = s.rename_file("d", "e", &clock("a", 2), "a").await.unwrap();
                    assert_eq!(moved.result, RenameResult::Renamed);
                    assert!(s.stat("d").await.unwrap().is_none());
                    // The file's clock moved with it.
                    let (_, stored) = s.stat("e/f").await.unwrap().unwrap();
                    assert_eq!(stored.0, clock("a", 1).0);

                    // So a concurrent edit by another device is a conflict.
                    // With the clock left behind it would look like a first
                    // write and replace "mine" without a trace.
                    let theirs = s
                        .write_file("e/f", b"theirs", &clock("b", 1), "b")
                        .await
                        .unwrap();
                    assert_eq!(theirs.result, WriteResult::Conflict);
                    let copy = theirs.conflict_path.unwrap();
                    assert_eq!(s.read_file("e/f", 0, 100).await.unwrap(), b"mine");
                    assert_eq!(s.read_file(&copy, 0, 100).await.unwrap(), b"theirs");
                }

                #[tokio::test]
                async fn renamed_directory_keeps_nested_tombstones() {
                    let dir = tempfile::tempdir().unwrap();
                    let s = host(dir.path());
                    s.mkdir_file("d", &clock("a", 1), "a").await.unwrap();
                    s.write_file("d/f", b"x", &clock("a", 1), "a")
                        .await
                        .unwrap();
                    s.delete_file("d/f", &clock("a", 2), "a").await.unwrap();
                    s.rename_file("d", "e", &clock("a", 3), "a").await.unwrap();

                    // A device that never saw the delete writes the old
                    // version back. The tombstone moved with the directory, so
                    // it is recognised as stale instead of resurrecting.
                    let late = s
                        .write_file("e/f", b"old", &clock("a", 1), "a")
                        .await
                        .unwrap();
                    assert_eq!(late.result, WriteResult::Stale);
                }

                #[tokio::test]
                async fn a_directory_cannot_move_into_itself() {
                    let dir = tempfile::tempdir().unwrap();
                    let s = host(dir.path());
                    s.mkdir_file("d", &clock("a", 1), "a").await.unwrap();
                    s.write_file("d/f", b"x", &clock("a", 1), "a")
                        .await
                        .unwrap();
                    let err = s
                        .rename_file("d", "d/inner", &clock("a", 2), "a")
                        .await
                        .unwrap_err();
                    assert!(matches!(
                        err.downcast_ref::<StorageError>(),
                        Some(StorageError::InvalidArgument(_))
                    ));
                    assert_eq!(s.read_file("d/f", 0, 10).await.unwrap(), b"x");
                    assert!(s.stat("d/inner").await.unwrap().is_none());
                }

                #[tokio::test]
                async fn an_empty_directory_can_be_deleted() {
                    let dir = tempfile::tempdir().unwrap();
                    let s = host(dir.path());
                    s.mkdir_file("d", &clock("a", 1), "a").await.unwrap();
                    let r = s.delete_file("d", &clock("a", 2), "a").await.unwrap();
                    assert_eq!(r.result, DeleteResult::Deleted);
                    assert!(s.stat("d").await.unwrap().is_none());
                }

                #[tokio::test]
                async fn a_directory_with_entries_cannot_be_deleted() {
                    let dir = tempfile::tempdir().unwrap();
                    let s = host(dir.path());
                    s.mkdir_file("d", &clock("a", 1), "a").await.unwrap();
                    s.write_file("d/f", b"x", &clock("a", 1), "a")
                        .await
                        .unwrap();
                    let err = s.delete_file("d", &clock("a", 2), "a").await.unwrap_err();
                    assert!(matches!(
                        err.downcast_ref::<StorageError>(),
                        Some(StorageError::NotEmpty(_))
                    ));
                    // Nothing was removed, and the directory can go once it is empty.
                    assert_eq!(s.read_file("d/f", 0, 10).await.unwrap(), b"x");
                    s.delete_file("d/f", &clock("a", 2), "a").await.unwrap();
                    let r = s.delete_file("d", &clock("a", 2), "a").await.unwrap();
                    assert_eq!(r.result, DeleteResult::Deleted);
                }

                #[tokio::test]
                async fn concurrent_trees_below_one_parent_merge() {
                    let dir = tempfile::tempdir().unwrap();
                    let s = host(dir.path());
                    // Device a builds a/b/c/d and puts a file in it.
                    for (i, p) in ["a", "a/b", "a/b/c", "a/b/c/d"].iter().enumerate() {
                        let r = s
                            .mkdir_file(p, &clock("a", i as u64 + 1), "a")
                            .await
                            .unwrap();
                        assert_eq!(r.result, MkdirResult::Applied);
                    }
                    s.write_file("a/b/c/d/x", b"from a", &clock("a", 1), "a")
                        .await
                        .unwrap();

                    // Device b, without seeing that, builds a/b/c/e. Every
                    // shared ancestor is a concurrent mkdir.
                    for (i, p) in ["a", "a/b", "a/b/c", "a/b/c/e"].iter().enumerate() {
                        let r = s
                            .mkdir_file(p, &clock("b", i as u64 + 1), "b")
                            .await
                            .unwrap();
                        assert_eq!(r.result, MkdirResult::Applied, "{p}");
                        assert!(r.conflict_path.is_none(), "{p} was moved aside");
                    }
                    s.write_file("a/b/c/e/y", b"from b", &clock("b", 1), "b")
                        .await
                        .unwrap();

                    // One tree holding both branches, nothing renamed or lost.
                    let names: Vec<String> = s
                        .list_dir("a/b/c")
                        .await
                        .unwrap()
                        .into_iter()
                        .map(|e| e.name)
                        .collect();
                    assert!(names.contains(&"d".to_string()) && names.contains(&"e".to_string()));
                    assert_eq!(names.len(), 2, "{names:?}");
                    assert_eq!(s.read_file("a/b/c/d/x", 0, 10).await.unwrap(), b"from a");
                    assert_eq!(s.read_file("a/b/c/e/y", 0, 10).await.unwrap(), b"from b");
                    // The directory's clock now records both creators.
                    let (_, merged) = s.stat("a/b/c").await.unwrap().unwrap();
                    assert!(merged.0.contains_key("a") && merged.0.contains_key("b"));
                }

                #[tokio::test]
                async fn errors_keep_their_kind() {
                    let dir = tempfile::tempdir().unwrap();
                    let s = host(dir.path());
                    let missing = s.list_dir("nope").await.unwrap_err();
                    assert!(matches!(
                        missing.downcast_ref::<StorageError>(),
                        Some(StorageError::NotFound(_))
                    ));
                }

                #[tokio::test]
                async fn write_under_a_file_parent_is_a_defined_error() {
                    let dir = tempfile::tempdir().unwrap();
                    let s = host(dir.path());
                    s.write_file("f", b"keep", &clock("a", 1), "a")
                        .await
                        .unwrap();

                    let is_parent_is_file = |e: &anyhow::Error| {
                        matches!(
                            e.downcast_ref::<StorageError>(),
                            Some(StorageError::ParentIsFile(_))
                        )
                    };
                    let whole = s
                        .write_file("f/child", b"x", &clock("a", 2), "a")
                        .await
                        .unwrap_err();
                    assert!(is_parent_is_file(&whole), "{whole:#}");
                    let streamed = s
                        .write_file_stream(
                            "f/child",
                            tokio_stream::iter(vec![Ok(b"x".to_vec())]),
                            &clock("a", 2),
                            "a",
                        )
                        .await
                        .unwrap_err();
                    assert!(is_parent_is_file(&streamed), "{streamed:#}");
                    let made = s
                        .mkdir_file("f/sub", &clock("a", 2), "a")
                        .await
                        .unwrap_err();
                    assert!(is_parent_is_file(&made), "{made:#}");

                    // Nothing changed: the file is intact and no clock or
                    // leftover temp file was recorded for the child.
                    assert_eq!(s.read_file("f", 0, 10).await.unwrap(), b"keep");
                    assert!(s.stat("f/child").await.unwrap().is_none());
                    let names: Vec<_> = s
                        .list_dir("")
                        .await
                        .unwrap()
                        .into_iter()
                        .map(|e| e.name)
                        .collect();
                    assert_eq!(names, vec!["f".to_string()]);
                }

                #[tokio::test]
                async fn path_escape_is_rejected() {
                    let dir = tempfile::tempdir().unwrap();
                    let s = host(dir.path());
                    assert!(s
                        .write_file("../escape", b"x", &clock("a", 1), "a")
                        .await
                        .is_err());
                    assert!(!dir.path().join("escape").exists());
                }
            }
        };
    }

    conformance!(local_fs, local);
    conformance!(saf_backend, saf);
}
