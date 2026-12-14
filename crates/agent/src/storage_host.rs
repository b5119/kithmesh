//! [`Storage`] for a local directory.
//!
//! Every call goes through the same `FileServiceImpl` handlers the gRPC server
//! uses, so path confinement and conflict resolution cannot drift apart.

// tonic's `Status` is a large error type; the handlers called here return it.
#![allow(clippy::result_large_err)]

use anyhow::{Context, Result};
use nexus_proto::fs::v1::{
    delete_file_response, file_service_server::FileService, mkdir_file_response,
    rename_file_response, write_file_response, DeleteFileRequest, ListDirRequest, MkdirFileRequest,
    ReadFileRequest, RenameFileRequest, StatRequest, WriteFileRequest,
};
use tokio_stream::StreamExt;
use tonic::Request;

use crate::host::FileServiceImpl;
use crate::storage::{
    DeleteResult, FileEntry, MkdirResult, Outcome, RenameResult, Storage, StorageError,
    VectorClock, WriteResult,
};

/// Storage implementation backed by the native host agent's file service.
pub struct StorageHost {
    inner: FileServiceImpl,
}

impl StorageHost {
    pub fn new(inner: FileServiceImpl) -> Self {
        StorageHost { inner }
    }
}

/// Keeps the status codes callers care about (not found, escape attempts, bad
/// arguments) as typed errors instead of flattening them.
fn err(s: tonic::Status) -> anyhow::Error {
    let m = s.message().to_string();
    match s.code() {
        tonic::Code::NotFound => StorageError::NotFound(m).into(),
        tonic::Code::PermissionDenied => StorageError::PermissionDenied(m).into(),
        tonic::Code::InvalidArgument => StorageError::InvalidArgument(m).into(),
        _ => anyhow::anyhow!(m),
    }
}

fn entry(e: nexus_proto::fs::v1::FileEntry) -> FileEntry {
    FileEntry {
        name: e.name,
        is_dir: e.is_dir,
        size_bytes: e.size_bytes,
        modified_unix: e.modified_unix,
    }
}

fn to_proto(c: &VectorClock) -> Option<nexus_proto::fs::v1::VectorClock> {
    Some(nexus_proto::fs::v1::VectorClock {
        counters: c.0.iter().map(|(k, v)| (k.clone(), *v)).collect(),
    })
}

fn from_proto(c: Option<nexus_proto::fs::v1::VectorClock>) -> VectorClock {
    VectorClock(
        c.map(|c| c.counters.into_iter().collect())
            .unwrap_or_default(),
    )
}

fn outcome<R>(
    result: R,
    clock: Option<nexus_proto::fs::v1::VectorClock>,
    conflict_path: String,
) -> Outcome<R> {
    Outcome {
        result,
        clock: from_proto(clock),
        conflict_path: Some(conflict_path).filter(|p| !p.is_empty()),
    }
}

impl Storage for StorageHost {
    async fn list_dir(&self, path: &str) -> Result<Vec<FileEntry>> {
        let req = Request::new(ListDirRequest { path: path.into() });
        let resp = self.inner.list_dir(req).await.map_err(err)?.into_inner();
        Ok(resp.entries.into_iter().map(entry).collect())
    }

    async fn stat(&self, path: &str) -> Result<Option<(FileEntry, VectorClock)>> {
        let req = Request::new(StatRequest { path: path.into() });
        let resp = self.inner.stat(req).await.map_err(err)?.into_inner();
        if !resp.found {
            return Ok(None);
        }
        let found = resp.entry.context("stat found a path but sent no entry")?;
        Ok(Some((entry(found), from_proto(resp.clock))))
    }

    async fn read_file(&self, path: &str, offset: u64, length: u64) -> Result<Vec<u8>> {
        let req = Request::new(ReadFileRequest {
            path: path.into(),
            offset,
            length,
        });
        let mut stream = self.inner.read_file(req).await.map_err(err)?.into_inner();
        let mut data = Vec::new();
        while let Some(chunk) = stream.next().await {
            data.extend_from_slice(&chunk.map_err(err)?.data);
        }
        Ok(data)
    }

    async fn write_file(
        &self,
        path: &str,
        data: &[u8],
        clock: &VectorClock,
        writer_device_id: &str,
    ) -> Result<Outcome<WriteResult>> {
        let req = Request::new(WriteFileRequest {
            path: path.into(),
            data: data.to_vec(),
            clock: to_proto(clock),
            writer_device_id: writer_device_id.into(),
        });
        let resp = self.inner.write_file(req).await.map_err(err)?.into_inner();
        use write_file_response::Result as Wire;
        let result = match Wire::try_from(resp.result)? {
            Wire::Applied => WriteResult::Applied,
            Wire::Stale => WriteResult::Stale,
            Wire::Conflict => WriteResult::Conflict,
        };
        Ok(outcome(result, resp.clock, resp.conflict_path))
    }

    async fn write_file_stream<S>(
        &self,
        path: &str,
        chunks: S,
        clock: &VectorClock,
        writer_device_id: &str,
    ) -> Result<Outcome<WriteResult>>
    where
        S: tokio_stream::Stream<Item = Result<Vec<u8>>> + Send + Unpin,
    {
        let chunks = chunks.map(|c| c.map_err(|e| tonic::Status::internal(e.to_string())));
        let resp = self
            .inner
            .write_stream(
                path.into(),
                to_proto(clock),
                writer_device_id.into(),
                chunks,
            )
            .await
            .map_err(err)?
            .into_inner();
        use write_file_response::Result as Wire;
        let result = match Wire::try_from(resp.result)? {
            Wire::Applied => WriteResult::Applied,
            Wire::Stale => WriteResult::Stale,
            Wire::Conflict => WriteResult::Conflict,
        };
        Ok(outcome(result, resp.clock, resp.conflict_path))
    }

    async fn mkdir_file(
        &self,
        path: &str,
        clock: &VectorClock,
        writer_device_id: &str,
    ) -> Result<Outcome<MkdirResult>> {
        let req = Request::new(MkdirFileRequest {
            path: path.into(),
            clock: to_proto(clock),
            writer_device_id: writer_device_id.into(),
        });
        let resp = self.inner.mkdir_file(req).await.map_err(err)?.into_inner();
        use mkdir_file_response::Result as Wire;
        let result = match Wire::try_from(resp.result)? {
            Wire::Applied => MkdirResult::Applied,
            Wire::Stale => MkdirResult::Stale,
            Wire::Conflict => MkdirResult::Conflict,
        };
        Ok(outcome(result, resp.clock, resp.conflict_path))
    }

    async fn delete_file(
        &self,
        path: &str,
        clock: &VectorClock,
        writer_device_id: &str,
    ) -> Result<Outcome<DeleteResult>> {
        let req = Request::new(DeleteFileRequest {
            path: path.into(),
            clock: to_proto(clock),
            writer_device_id: writer_device_id.into(),
        });
        let resp = self.inner.delete_file(req).await.map_err(err)?.into_inner();
        use delete_file_response::Result as Wire;
        let result = match Wire::try_from(resp.result)? {
            Wire::Deleted => DeleteResult::Deleted,
            Wire::Stale => DeleteResult::Stale,
            Wire::Conflict => DeleteResult::Conflict,
            Wire::NotFound => DeleteResult::NotFound,
        };
        Ok(outcome(result, resp.clock, String::new()))
    }

    async fn rename_file(
        &self,
        old_path: &str,
        new_path: &str,
        clock: &VectorClock,
        writer_device_id: &str,
    ) -> Result<Outcome<RenameResult>> {
        let req = Request::new(RenameFileRequest {
            old_path: old_path.into(),
            new_path: new_path.into(),
            clock: to_proto(clock),
            writer_device_id: writer_device_id.into(),
        });
        let resp = self.inner.rename_file(req).await.map_err(err)?.into_inner();
        use rename_file_response::Result as Wire;
        let result = match Wire::try_from(resp.result)? {
            Wire::Renamed => RenameResult::Renamed,
            Wire::Stale => RenameResult::Stale,
            Wire::Conflict => RenameResult::Conflict,
            Wire::NotFound => RenameResult::NotFound,
        };
        Ok(outcome(result, resp.clock, resp.conflict_path))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host(dir: &std::path::Path) -> StorageHost {
        let root = dir.join("root");
        std::fs::create_dir(&root).unwrap();
        StorageHost::new(FileServiceImpl::open(&root, dir).unwrap())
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
