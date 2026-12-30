//! gRPC `FileService` over any [`Storage`] (ADR 0017).
//!
//! The server no longer needs to know where files live: swap the backend and
//! the same wire protocol, auth interceptor and TLS setup keep working.

// tonic's service trait mandates `Result<_, tonic::Status>`.
#![allow(clippy::result_large_err)]

use std::pin::Pin;

use nexus_proto::fs::v1::{
    delete_file_response, file_service_server::FileService, mkdir_file_response,
    rename_file_response, write_file_response, DeleteFileRequest, DeleteFileResponse,
    ListDirRequest, ListDirResponse, MkdirFileRequest, MkdirFileResponse, ReadFileChunk,
    ReadFileRequest, RenameFileRequest, RenameFileResponse, StatRequest, StatResponse,
    WriteFileChunk, WriteFileRequest, WriteFileResponse,
};
use tokio_stream::{Stream, StreamExt};
use tonic::{Request, Response, Status};

use crate::storage::{
    DeleteResult, MkdirResult, Outcome, RenameResult, Storage, StorageError, VectorClock,
    WriteResult,
};

/// Same chunk size the file host has always used for reads.
const CHUNK_SIZE: u64 = 256 * 1024;

pub struct StorageService<S> {
    storage: std::sync::Arc<S>,
}

impl<S: Storage> StorageService<S> {
    pub fn new(storage: S) -> Self {
        Self {
            storage: std::sync::Arc::new(storage),
        }
    }
}

/// Lets callers (tests, GC wiring) reach the storage behind the service.
impl<S> std::ops::Deref for StorageService<S> {
    type Target = S;
    fn deref(&self) -> &S {
        &self.storage
    }
}

fn status(e: anyhow::Error) -> Status {
    match e.downcast_ref::<StorageError>() {
        Some(StorageError::NotFound(m)) => Status::not_found(m.clone()),
        Some(StorageError::PermissionDenied(m)) => Status::permission_denied(m.clone()),
        Some(StorageError::InvalidArgument(m)) => Status::invalid_argument(m.clone()),
        Some(StorageError::ParentIsFile(m)) => Status::failed_precondition(m.clone()),
        // The message starts with "directory not empty" so a client can tell this
        // from ParentIsFile, which shares the status code.
        Some(StorageError::NotEmpty(m)) => Status::failed_precondition(m.clone()),
        None => Status::internal(format!("{e:#}")),
    }
}

fn clock_in(c: Option<nexus_proto::fs::v1::VectorClock>) -> VectorClock {
    VectorClock(
        c.map(|c| c.counters.into_iter().collect())
            .unwrap_or_default(),
    )
}

fn clock_out(c: &VectorClock) -> Option<nexus_proto::fs::v1::VectorClock> {
    Some(nexus_proto::fs::v1::VectorClock {
        counters: c.0.iter().map(|(k, v)| (k.clone(), *v)).collect(),
    })
}

fn conflict(o: &Outcome<impl Sized>) -> String {
    o.conflict_path.clone().unwrap_or_default()
}

#[tonic::async_trait]
impl<S: Storage + 'static> FileService for StorageService<S> {
    async fn list_dir(
        &self,
        request: Request<ListDirRequest>,
    ) -> Result<Response<ListDirResponse>, Status> {
        let entries = self
            .storage
            .list_dir(&request.into_inner().path)
            .await
            .map_err(status)?
            .into_iter()
            .map(|e| nexus_proto::fs::v1::FileEntry {
                name: e.name,
                is_dir: e.is_dir,
                size_bytes: e.size_bytes,
                modified_unix: e.modified_unix,
            })
            .collect();
        Ok(Response::new(ListDirResponse { entries }))
    }

    async fn stat(&self, request: Request<StatRequest>) -> Result<Response<StatResponse>, Status> {
        let path = request.into_inner().path;
        // A path that cannot be resolved is reported as "not found", as before.
        let found = self.storage.stat(&path).await.unwrap_or(None);
        Ok(Response::new(match found {
            Some((e, clock)) => StatResponse {
                entry: Some(nexus_proto::fs::v1::FileEntry {
                    name: e.name,
                    is_dir: e.is_dir,
                    size_bytes: e.size_bytes,
                    modified_unix: e.modified_unix,
                }),
                found: true,
                clock: clock_out(&clock),
            },
            None => StatResponse {
                entry: None,
                found: false,
                clock: None,
            },
        }))
    }

    type ReadFileStream = Pin<Box<dyn Stream<Item = Result<ReadFileChunk, Status>> + Send>>;

    async fn read_file(
        &self,
        request: Request<ReadFileRequest>,
    ) -> Result<Response<Self::ReadFileStream>, Status> {
        let req = request.into_inner();
        // Read the first chunk now so a missing file fails the call itself.
        let first_len = req.length.min(CHUNK_SIZE);
        let first = if first_len == 0 {
            Vec::new()
        } else {
            self.storage
                .read_file(&req.path, req.offset, first_len)
                .await
                .map_err(status)?
        };
        let storage = self.storage.clone();
        let stream = async_stream::try_stream! {
            let mut offset = req.offset;
            let mut left = req.length;
            let mut want = first_len;
            let mut data = first;
            loop {
                let got = data.len() as u64;
                if got == 0 {
                    break;
                }
                offset += got;
                left -= got;
                // A read shorter than asked for means end of file.
                let short = got < want;
                yield ReadFileChunk { data };
                if left == 0 || short {
                    break;
                }
                want = left.min(CHUNK_SIZE);
                data = storage
                    .read_file(&req.path, offset, want)
                    .await
                    .map_err(status)?;
            }
        };
        Ok(Response::new(Box::pin(stream)))
    }

    async fn write_file(
        &self,
        request: Request<WriteFileRequest>,
    ) -> Result<Response<WriteFileResponse>, Status> {
        let r = request.into_inner();
        let o = self
            .storage
            .write_file(&r.path, &r.data, &clock_in(r.clock), &r.writer_device_id)
            .await
            .map_err(status)?;
        Ok(Response::new(write_resp(o)))
    }

    async fn write_file_stream(
        &self,
        request: Request<tonic::Streaming<WriteFileChunk>>,
    ) -> Result<Response<WriteFileResponse>, Status> {
        let mut stream = request.into_inner();
        let init = stream
            .message()
            .await?
            .ok_or_else(|| Status::invalid_argument("empty write stream"))?;
        if init.path.is_empty() {
            return Err(Status::invalid_argument("first chunk must set path"));
        }
        let chunks = tokio_stream::once(Ok(init.data))
            .chain(stream.map(|r| r.map(|c| c.data).map_err(anyhow::Error::from)));
        let o = self
            .storage
            .write_file_stream(
                &init.path,
                chunks,
                &clock_in(init.clock),
                &init.writer_device_id,
            )
            .await
            .map_err(status)?;
        Ok(Response::new(write_resp(o)))
    }

    async fn delete_file(
        &self,
        request: Request<DeleteFileRequest>,
    ) -> Result<Response<DeleteFileResponse>, Status> {
        let r = request.into_inner();
        let o = self
            .storage
            .delete_file(&r.path, &clock_in(r.clock), &r.writer_device_id)
            .await
            .map_err(status)?;
        use delete_file_response::Result as Wire;
        let result = match o.result {
            DeleteResult::Deleted => Wire::Deleted,
            DeleteResult::Stale => Wire::Stale,
            DeleteResult::Conflict => Wire::Conflict,
            DeleteResult::NotFound => Wire::NotFound,
        };
        Ok(Response::new(DeleteFileResponse {
            result: result as i32,
            clock: clock_out(&o.clock),
        }))
    }

    async fn rename_file(
        &self,
        request: Request<RenameFileRequest>,
    ) -> Result<Response<RenameFileResponse>, Status> {
        let r = request.into_inner();
        let o = self
            .storage
            .rename_file(
                &r.old_path,
                &r.new_path,
                &clock_in(r.clock),
                &r.writer_device_id,
            )
            .await
            .map_err(status)?;
        use rename_file_response::Result as Wire;
        let result = match o.result {
            RenameResult::Renamed => Wire::Renamed,
            RenameResult::Stale => Wire::Stale,
            RenameResult::Conflict => Wire::Conflict,
            RenameResult::NotFound => Wire::NotFound,
        };
        Ok(Response::new(RenameFileResponse {
            result: result as i32,
            clock: clock_out(&o.clock),
            conflict_path: conflict(&o),
        }))
    }

    async fn mkdir_file(
        &self,
        request: Request<MkdirFileRequest>,
    ) -> Result<Response<MkdirFileResponse>, Status> {
        let r = request.into_inner();
        let o = self
            .storage
            .mkdir_file(&r.path, &clock_in(r.clock), &r.writer_device_id)
            .await
            .map_err(status)?;
        use mkdir_file_response::Result as Wire;
        let result = match o.result {
            MkdirResult::Applied => Wire::Applied,
            MkdirResult::Stale => Wire::Stale,
        };
        Ok(Response::new(MkdirFileResponse {
            result: result as i32,
            clock: clock_out(&o.clock),
            conflict_path: conflict(&o),
        }))
    }
}

fn write_resp(o: Outcome<WriteResult>) -> WriteFileResponse {
    use write_file_response::Result as Wire;
    let result = match o.result {
        WriteResult::Applied => Wire::Applied,
        WriteResult::Stale => Wire::Stale,
        WriteResult::Conflict => Wire::Conflict,
    };
    WriteFileResponse {
        result: result as i32,
        clock: clock_out(&o.clock),
        conflict_path: conflict(&o),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::local_fs::LocalFs;
    use crate::synced::Synced;
    use nexus_proto::fs::v1::file_service_client::FileServiceClient;
    use nexus_proto::fs::v1::file_service_server::FileServiceServer;

    async fn client(dir: &std::path::Path) -> FileServiceClient<tonic::transport::Channel> {
        let root = dir.join("root");
        std::fs::create_dir(&root).unwrap();
        let svc = StorageService::new(Synced::open(LocalFs::new(&root).unwrap(), dir).unwrap());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(FileServiceServer::new(svc))
                .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)),
        );
        FileServiceClient::connect(format!("http://{addr}"))
            .await
            .unwrap()
    }

    fn clock(n: u64) -> Option<nexus_proto::fs::v1::VectorClock> {
        Some(nexus_proto::fs::v1::VectorClock {
            counters: [("a".to_string(), n)].into_iter().collect(),
        })
    }

    async fn read(
        c: &mut FileServiceClient<tonic::transport::Channel>,
        path: &str,
        offset: u64,
        length: u64,
    ) -> Result<Vec<u8>, Status> {
        let mut s = c
            .read_file(ReadFileRequest {
                path: path.into(),
                offset,
                length,
            })
            .await?
            .into_inner();
        let mut out = Vec::new();
        while let Some(chunk) = s.message().await? {
            out.extend_from_slice(&chunk.data);
        }
        Ok(out)
    }

    /// The phone app's transfer pattern (ADR 0021): make the folders, upload in 256 KiB chunks,
    /// download the whole file back in one request, and overwrite with a bumped clock.
    #[tokio::test]
    async fn phone_style_upload_and_download_round_trip() {
        use nexus_proto::fs::v1::MkdirFileRequest;
        let dir = tempfile::tempdir().unwrap();
        let mut c = client(dir.path()).await;
        for p in ["/Received", "/Received/Trip"] {
            c.mkdir_file(MkdirFileRequest {
                path: p.into(),
                clock: clock(1),
                writer_device_id: "a".into(),
            })
            .await
            .unwrap();
        }

        // 24 MiB so many chunks are in flight; content varies so a reorder would show.
        let data: Vec<u8> = (0..24 * 1024 * 1024u32)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8)
            .collect();
        let upload = |bytes: &[u8], n: u64| {
            let mut chunks = Vec::new();
            for (i, part) in bytes.chunks(256 * 1024).enumerate() {
                chunks.push(WriteFileChunk {
                    path: if i == 0 {
                        "/Received/Trip/video.bin".into()
                    } else {
                        String::new()
                    },
                    clock: if i == 0 { clock(n) } else { None },
                    writer_device_id: if i == 0 { "a".into() } else { String::new() },
                    data: part.to_vec(),
                });
            }
            tokio_stream::iter(chunks)
        };
        let r = c
            .write_file_stream(upload(&data, 1))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(r.result, write_file_response::Result::Applied as i32);

        let got = read(&mut c, "/Received/Trip/video.bin", 0, data.len() as u64)
            .await
            .unwrap();
        assert!(
            got == data,
            "downloaded bytes differ from what was uploaded"
        );

        // Sending the same name again with a newer clock replaces it.
        let newer = vec![7u8; 1000];
        let r = c
            .write_file_stream(upload(&newer, 2))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(r.result, write_file_response::Result::Applied as i32);
        assert_eq!(
            read(&mut c, "/Received/Trip/video.bin", 0, 1000)
                .await
                .unwrap(),
            newer
        );

        // An older clock is refused, and the newer file is untouched.
        let r = c
            .write_file_stream(upload(&data, 1))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(r.result, write_file_response::Result::Stale as i32);
        assert_eq!(
            read(&mut c, "/Received/Trip/video.bin", 0, 1000)
                .await
                .unwrap(),
            newer
        );
    }

    /// An empty file still arrives: the first chunk carries the path and no bytes.
    #[tokio::test]
    async fn empty_file_upload_creates_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = client(dir.path()).await;
        let first = WriteFileChunk {
            path: "empty.txt".into(),
            clock: clock(1),
            writer_device_id: "a".into(),
            data: Vec::new(),
        };
        c.write_file_stream(tokio_stream::iter(vec![first]))
            .await
            .unwrap();
        let st = c
            .stat(StatRequest {
                path: "empty.txt".into(),
            })
            .await
            .unwrap()
            .into_inner();
        assert!(st.found);
        assert_eq!(st.entry.unwrap().size_bytes, 0);
    }

    #[tokio::test]
    async fn streamed_write_then_chunked_ranged_reads() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = client(dir.path()).await;
        // Three and a bit 64 KiB chunks.
        let data: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        let first = WriteFileChunk {
            path: "f.bin".into(),
            clock: clock(1),
            writer_device_id: "a".into(),
            data: data[..70_000].to_vec(),
        };
        let rest = WriteFileChunk {
            data: data[70_000..].to_vec(),
            ..Default::default()
        };
        let r = c
            .write_file_stream(tokio_stream::iter(vec![first, rest]))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(r.result, write_file_response::Result::Applied as i32);

        assert_eq!(read(&mut c, "f.bin", 0, 200_000).await.unwrap(), data);
        assert_eq!(
            read(&mut c, "f.bin", 65_000, 70_000).await.unwrap(),
            data[65_000..135_000]
        );
        // Asking past the end returns what exists; zero length returns nothing.
        assert_eq!(
            read(&mut c, "f.bin", 199_000, 50_000).await.unwrap(),
            data[199_000..]
        );
        assert!(read(&mut c, "f.bin", 0, 0).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn status_codes_survive_the_trait() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = client(dir.path()).await;
        let missing = read(&mut c, "nope", 0, 10).await.unwrap_err();
        assert_eq!(missing.code(), tonic::Code::NotFound);
        let escape = c
            .write_file(WriteFileRequest {
                path: "../x".into(),
                data: vec![1],
                clock: clock(1),
                writer_device_id: "a".into(),
            })
            .await
            .unwrap_err();
        assert_ne!(escape.code(), tonic::Code::Ok);
        assert!(!dir.path().join("x").exists());
        let stat = c
            .stat(StatRequest {
                path: "nope".into(),
            })
            .await
            .unwrap()
            .into_inner();
        assert!(!stat.found);
    }

    #[tokio::test]
    async fn write_below_a_file_parent_is_failed_precondition() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = client(dir.path()).await;
        c.write_file(WriteFileRequest {
            path: "f".into(),
            data: b"keep".to_vec(),
            clock: clock(1),
            writer_device_id: "a".into(),
        })
        .await
        .unwrap();

        let err = c
            .write_file(WriteFileRequest {
                path: "f/child".into(),
                data: vec![1],
                clock: clock(1),
                writer_device_id: "a".into(),
            })
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::FailedPrecondition);

        let err = c
            .mkdir_file(MkdirFileRequest {
                path: "f/sub".into(),
                clock: clock(1),
                writer_device_id: "a".into(),
            })
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::FailedPrecondition);

        assert_eq!(read(&mut c, "f", 0, 10).await.unwrap(), b"keep");
    }

    #[tokio::test]
    async fn conflicts_report_the_copy_path() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = client(dir.path()).await;
        let w = |data: &[u8], dev: &str| WriteFileRequest {
            path: "f".into(),
            data: data.to_vec(),
            clock: Some(nexus_proto::fs::v1::VectorClock {
                counters: [(dev.to_string(), 1)].into_iter().collect(),
            }),
            writer_device_id: dev.into(),
        };
        c.write_file(w(b"one", "a")).await.unwrap();
        let r = c.write_file(w(b"two", "b")).await.unwrap().into_inner();
        assert_eq!(r.result, write_file_response::Result::Conflict as i32);
        assert_eq!(read(&mut c, &r.conflict_path, 0, 10).await.unwrap(), b"two");
    }
}
