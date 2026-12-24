//! The HOST role: implements FileService over gRPC, serving this
//! device's own files to whatever client agent connects (typically
//! the Dell's nexus-fs FUSE mount).
//!
//! Deliberately naive for milestone 1 — direct std::fs calls,
//! no caching, no auth/pairing check yet (that's the control-plane
//! piece, added once this data-plane path is proven). Do not expose
//! this on an untrusted network as-is.

// tonic's service trait mandates `Result<_, tonic::Status>`, and Status is a
// large (~176 byte) error type that can't be boxed without breaking the trait.
// Scoped to this module (the only place that surface lives in this crate)
// rather than crate-wide, so the lint stays active everywhere else.
#![allow(clippy::result_large_err)]

use crate::backend::Backend;
use anyhow::Result;
#[cfg(test)]
use nexus_common::VectorClock;
use nexus_common::{ClockStore, TombstoneStore};
use nexus_proto::fs::v1::file_service_server::FileServiceServer;
use nexus_proto::stream::v1::stream_service_server::StreamServiceServer;
use rustls_pki_types::CertificateDer;
use std::path::PathBuf;
use std::sync::Arc;
use tonic::transport::server::{TcpConnectInfo, TlsConnectInfo};
use tonic::transport::{Certificate, Identity, Server, ServerTlsConfig};
use tonic::{Request, Status};

/// gRPC metadata header carrying the shared-secret auth token (ADR 0004).
const AUTH_HEADER: &str = "x-nexus-token";

#[cfg(test)]
const CHUNK_SIZE: usize = 64 * 1024; // 64KiB — small enough to keep memory flat,
                                     // large enough to not drown in RPC overhead
                                     // over a phone's wifi link.

/// Build a combined PEM trust anchor bundle from all paired peer certs.
/// Returns `None` when the store is empty (rustls rejects an empty root store).
///
/// Peers without a real cert (e.g. the Android viewer, which pairs with an
/// empty `initiator_cert_pem` and authenticates via token) are skipped —
/// otherwise an all-viewer trust store would yield zero valid CAs and
/// `client_ca_root` would fail at server startup.
fn build_peer_ca_pem(peers: &crate::pairing::PeersStore) -> Option<String> {
    let mut combined = String::new();
    for (_, entry) in &peers.list() {
        let pem = entry.cert_pem.trim();
        if pem.is_empty() {
            continue;
        }
        combined.push_str(pem);
        combined.push('\n');
    }
    if combined.is_empty() {
        return None;
    }
    Some(combined)
}

/// Extract the DeviceId (UUID) from a DER-encoded certificate's DNS SAN.
fn extract_device_id_from_cert(cert_der: &CertificateDer<'_>) -> Option<nexus_common::DeviceId> {
    let params = rcgen::CertificateParams::from_ca_cert_der(cert_der).ok()?;
    for san in &params.subject_alt_names {
        if let rcgen::SanType::DnsName(name) = san {
            if let Ok(u) = uuid::Uuid::try_parse(name.as_str()) {
                return Some(nexus_common::DeviceId(u));
            }
        }
    }
    None
}

#[cfg(test)]
fn clock_from_proto(c: &Option<nexus_proto::fs::v1::VectorClock>) -> VectorClock {
    match c {
        Some(pc) => VectorClock(pc.counters.iter().map(|(k, v)| (k.clone(), *v)).collect()),
        None => VectorClock::new(),
    }
}

/// Constant-time-ish comparison of the presented token against the expected
/// one — avoids leaking length/content via response timing. Cheap insurance;
/// the real limits of this auth model are documented in ADR 0004.
fn token_matches(presented: &[u8], expected: &[u8]) -> bool {
    if presented.len() != expected.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in presented.iter().zip(expected.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

// ---------------------------------------------------------------------------
// Garbage collection — periodic sweep (ADR 0011)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct GcConfig {
    pub interval: std::time::Duration,
    pub tombstone_ttl: std::time::Duration,
    pub max_entries: usize,
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Maximum keys removed under one `write_lock` acquisition. Each batch is a
/// single journal append, so a sweep of k keys costs O(k) writes rather than the
/// O(k * n) of rewriting the whole store per key, while the lock is still
/// released often enough for client writes to interleave.
const GC_BATCH: usize = 256;

/// Lock-and-remove helper for a batch: tries `write_lock` with a 100 ms timeout,
/// then removes the whole batch with one store operation. Returns the number
/// removed (0 if the lock was contested; those keys are retried next sweep).
async fn gc_remove_batch<F>(
    write_lock: &tokio::sync::Mutex<()>,
    keys: &[String],
    do_remove: F,
) -> u64
where
    F: FnOnce(&[String]) -> std::io::Result<usize>,
{
    let guard =
        tokio::time::timeout(std::time::Duration::from_millis(100), write_lock.lock()).await;

    match guard {
        Ok(guard) => {
            let result = do_remove(keys);
            drop(guard);
            tokio::task::yield_now().await;
            result.unwrap_or(0) as u64
        }
        Err(_) => {
            tracing::debug!(count = keys.len(), "GC skipping contested batch");
            0
        }
    }
}

/// Whether `key` still exists in the backend. A backend error counts as "exists":
/// GC removes bookkeeping only when it is sure the file is gone.
async fn still_exists<B: Backend>(backend: &B, key: &str) -> bool {
    !matches!(backend.stat(key).await, Ok(None))
}

/// Run one GC sweep cycle: TTL pass then cap enforcement.
/// `now` is a unix timestamp in seconds (injected for testability).
pub async fn gc_sweep<B: Backend>(
    backend: &B,
    clocks: &ClockStore,
    tombstones: &TombstoneStore,
    write_lock: &tokio::sync::Mutex<()>,
    config: &GcConfig,
    now: u64,
) -> anyhow::Result<()> {
    let ttl_secs = config.tombstone_ttl.as_secs();

    // Phase 1: TTL-based tombstone eviction
    let mut tombstone_removed = 0u64;
    let mut expired: Vec<String> = Vec::new();
    for (i, (key, entry)) in tombstones.entries().into_iter().enumerate() {
        if i % 256 == 255 {
            tokio::task::yield_now().await;
        }
        if entry.created_at > 0 && now.saturating_sub(entry.created_at) >= ttl_secs {
            // TOCTOU: file existence is checked outside write_lock, so a
            // concurrent write could recreate the file between this check
            // and the removal. Worst case: we remove a valid entry one sweep
            // early — acceptable per ADR 0011 (conservative default).
            if !still_exists(backend, &key).await {
                expired.push(key);
            }
        }
    }
    for chunk in expired.chunks(GC_BATCH) {
        tombstone_removed +=
            gc_remove_batch(write_lock, chunk, |keys| tombstones.remove_many(keys)).await;
    }

    // Phase 2: Orphaned clock entry removal (no file on disk, no tombstone)
    let mut orphaned_removed = 0u64;
    let mut orphaned: Vec<String> = Vec::new();
    for (i, (key, _)) in clocks.entries().into_iter().enumerate() {
        if i % 256 == 255 {
            tokio::task::yield_now().await;
        }
        if !tombstones.contains(&key) && !still_exists(backend, &key).await {
            orphaned.push(key);
        }
    }
    for chunk in orphaned.chunks(GC_BATCH) {
        orphaned_removed +=
            gc_remove_batch(write_lock, chunk, |keys| clocks.remove_many(keys)).await;
    }

    // Phase 3: Hard cap enforcement (after TTL pass). Sorting is O(n log n) once
    // per sweep (default every 6 h), which is not worth a selection algorithm.
    let clock_count = clocks.len();
    let tombstone_count = tombstones.len();

    if tombstone_count > config.max_entries {
        let mut entries = tombstones.entries();
        entries.sort_by_key(|(_, e)| e.created_at);
        let excess = tombstone_count - config.max_entries;
        let victims: Vec<String> = entries.into_iter().take(excess).map(|(k, _)| k).collect();
        for chunk in victims.chunks(GC_BATCH) {
            gc_remove_batch(write_lock, chunk, |keys| tombstones.remove_many(keys)).await;
        }
    }

    if clock_count > config.max_entries {
        let mut entries: Vec<_> = Vec::new();
        for (key, e) in clocks.entries() {
            if !tombstones.contains(&key) && !still_exists(backend, &key).await {
                entries.push((key, e));
            }
        }

        if entries.is_empty() {
            tracing::warn!(
                clock_count = clock_count,
                max_entries = config.max_entries,
                "clock store exceeds hard cap but all entries are for live files — increase --max-store-entries"
            );
        } else {
            entries.sort_by_key(|(_, e)| e.last_updated_at);
            let target_remove = clock_count.saturating_sub(config.max_entries);
            let victims: Vec<String> = entries
                .into_iter()
                .take(target_remove)
                .map(|(k, _)| k)
                .collect();
            for chunk in victims.chunks(GC_BATCH) {
                gc_remove_batch(write_lock, chunk, |keys| clocks.remove_many(keys)).await;
            }
        }
    }

    tracing::info!(
        tombstone_removed = tombstone_removed,
        orphaned_clock_removed = orphaned_removed,
        clock_count = clocks.len(),
        tombstone_count = tombstones.len(),
        "GC sweep complete"
    );

    Ok(())
}

/// Sweeps every `config.interval` until the task is aborted. Spawned by `run` for a
/// directory and by the Android host for a SAF tree.
pub async fn gc_loop<B: Backend>(
    backend: B,
    clocks: Arc<ClockStore>,
    tombstones: Arc<TombstoneStore>,
    write_lock: Arc<tokio::sync::Mutex<()>>,
    config: GcConfig,
) {
    loop {
        tokio::time::sleep(config.interval).await;
        let now = unix_now();
        if let Err(e) = gc_sweep(&backend, &clocks, &tombstones, &write_lock, &config, now).await {
            tracing::warn!("GC sweep failed: {e}");
        }
    }
}

/// The per-request auth check for the file service.
///
/// A client certificate that the TLS layer accepted must also belong to a
/// paired device, otherwise the request is refused. With no certificate the
/// shared token is required. Used by `run()` and by the mTLS integration test,
/// so the test exercises the real rule.
fn auth_interceptor(
    peers: Arc<crate::pairing::PeersStore>,
    expected: impl AsRef<str>,
) -> impl Fn(Request<()>) -> Result<Request<()>, Status> + Clone + Send + Sync + 'static {
    let expected = expected.as_ref().to_string();
    move |req: Request<()>| {
        // Path A: mTLS. The client presented a certificate that
        // WebPkiClientVerifier checked against the peer trust store.
        if let Some(certs) = req
            .extensions()
            .get::<TlsConnectInfo<TcpConnectInfo>>()
            .and_then(|tls| tls.peer_certs())
        {
            if let Some(cert_der) = certs.first() {
                let device_id = extract_device_id_from_cert(cert_der);
                match device_id {
                    Some(ref did) if peers.verify_cert_der(did, cert_der) => return Ok(req),
                    _ => return Err(Status::unauthenticated("client certificate not trusted")),
                }
            }
        }

        // Path B: token fallback (no client cert presented).
        match req.metadata().get(AUTH_HEADER) {
            Some(t) if token_matches(t.as_bytes(), expected.as_bytes()) => Ok(req),
            _ => Err(Status::unauthenticated("missing or invalid auth token")),
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn run(
    serve_dir: String,
    port: u16,
    auth_token: String,
    device_id: nexus_common::DeviceId,
    display_name: String,
    gc_interval_hours: u64,
    tombstone_ttl_hours: u64,
    max_store_entries: usize,
    enable_streaming: bool,
    fps: u32,
    quality: String,
) -> Result<()> {
    // Install the ring crypto provider for rustls (required in 0.23.41+).
    let _ = rustls::crypto::ring::default_provider().install_default();

    let root = PathBuf::from(&serve_dir)
        .canonicalize()
        .unwrap_or_else(|_| PathBuf::from(&serve_dir));

    std::fs::create_dir_all(&root)?;

    let cfg_dir = crate::config::config_dir()?;
    let clocks = Arc::new(ClockStore::open(cfg_dir.join("clocks.json"))?);
    let tombstones = Arc::new(TombstoneStore::open(cfg_dir.join("tombstones.json"))?);
    let write_lock = Arc::new(tokio::sync::Mutex::new(()));

    // Spawn the GC loop before starting the server.
    let gc_config = GcConfig {
        interval: std::time::Duration::from_secs(gc_interval_hours * 3600),
        tombstone_ttl: std::time::Duration::from_secs(tombstone_ttl_hours * 3600),
        max_entries: max_store_entries,
    };
    tokio::spawn(gc_loop(
        crate::local_fs::LocalFs::new(&root)?,
        clocks.clone(),
        tombstones.clone(),
        write_lock.clone(),
        gc_config,
    ));

    // Served through the `Storage` trait (ADR 0017) so other backends can
    // sit behind the same gRPC surface.
    let service = crate::storage_service::StorageService::new(crate::synced::Synced::new(
        crate::local_fs::LocalFs::new(&root)?,
        clocks,
        tombstones,
        write_lock,
    ));

    serve_storage(
        service,
        ServeOptions {
            port,
            auth_token,
            device_id,
            display_name,
            enable_streaming,
            fps,
            quality,
            approver: Arc::new(crate::approval::ZenityApprover),
            phone_stream: None,
            shutdown: None,
        },
    )
    .await
}

/// Everything `serve_storage` needs besides the storage itself.
pub struct ServeOptions {
    pub port: u16,
    pub auth_token: String,
    pub device_id: nexus_common::DeviceId,
    pub display_name: String,
    pub enable_streaming: bool,
    pub fps: u32,
    pub quality: String,
    /// Who answers "device X wants to pair". A dialog on a desktop, a
    /// notification on a phone.
    pub approver: Arc<dyn crate::approval::Approver>,
    /// Frames of a screen something else encodes (ADR 0019). When set, the
    /// same server also answers `StreamService`, behind the same auth.
    pub phone_stream: Option<Arc<crate::phone_stream::FrameHub>>,
    /// When this fires the server stops and its background tasks are aborted.
    /// `None` serves until the process exits.
    pub shutdown: Option<tokio::sync::oneshot::Receiver<()>>,
}

/// Serves any [`Storage`](crate::storage::Storage) over TLS gRPC with mTLS and
/// token auth, advertises it, and listens for pairing requests. Reads and
/// writes its identity and peer list under `config::config_dir()`.
pub async fn serve_storage<S: crate::storage::Storage + 'static>(
    service: crate::storage_service::StorageService<S>,
    opts: ServeOptions,
) -> Result<()> {
    let ServeOptions {
        port,
        auth_token,
        device_id,
        display_name,
        enable_streaming,
        fps,
        quality,
        approver,
        phone_stream,
        shutdown,
    } = opts;
    // rustls needs a process-wide crypto provider before any TLS use. Installing
    // twice is harmless, and callers other than `run` (the Android host) get here
    // without having installed one.
    let _ = rustls::crypto::ring::default_provider().install_default();

    let addr = format!("0.0.0.0:{port}").parse()?;
    let mut tasks: Vec<tokio::task::JoinHandle<()>> = Vec::new();

    // Load (or generate on first run) the self-signed TLS identity.
    let tls = crate::config::load_or_create_tls_identity(&device_id)?;
    let identity = Identity::from_pem(&tls.cert_pem, &tls.key_pem);

    // Open PeersStore and build a combined trust anchor for client certs.
    // When no peers exist, skip client_ca_root (rustls rejects empty roots).
    let peers_store = match crate::pairing::PeersStore::open() {
        Ok(store) => Arc::new(store),
        Err(e) => {
            tracing::warn!(error = %e, "peers.json unavailable; mTLS disabled");
            Arc::new(crate::pairing::PeersStore::empty())
        }
    };

    // Register mDNS service so other devices can discover this agent.
    // Held for the lifetime of the server; deregisters on drop.
    let _discovery = match crate::discovery::DiscoveryService::register(
        &device_id,
        port,
        &display_name,
        &peers_store,
    ) {
        Ok(svc) => {
            tracing::info!("mDNS discovery service registered");
            Some(svc)
        }
        Err(e) => {
            tracing::warn!(error = %e, "failed to register mDNS discovery service");
            None
        }
    };

    // Always-on pairing by approval: a device found over mDNS asks to pair and the
    // user clicks "Pair" in a dialog on this machine (no code to type). Failure here
    // (e.g. the port is taken) must not stop file serving.
    {
        let store = peers_store.clone();
        let (cert_pem, key_pem) = (tls.cert_pem.clone(), tls.key_pem.clone());
        let token = auth_token.clone();
        tasks.push(tokio::spawn(async move {
            if let Err(e) = crate::approval::run_approval_listener_with(
                crate::approval::APPROVAL_PORT,
                store,
                device_id,
                cert_pem,
                key_pem,
                token,
                approver,
            )
            .await
            {
                tracing::warn!(error = %e, "pairing approval listener stopped");
            }
        }));
    }

    // Multicast-free discovery: answer broadcast probes and announce this host on the
    // LAN, for networks (e.g. campus Wi-Fi) where mDNS gets no replies. Failure to bind
    // (port taken) must not stop file serving.
    match crate::beacon::bind_beacon_socket(crate::beacon::BEACON_PORT).await {
        Ok(socket) => {
            let beacon = crate::beacon::encode_beacon(
                &device_id.to_string(),
                &display_name,
                port,
                crate::approval::APPROVAL_PORT,
            );
            tasks.push(tokio::spawn(async move {
                crate::beacon::run_beacon(
                    Arc::new(socket),
                    crate::beacon::BEACON_PORT,
                    beacon,
                    crate::beacon::BEACON_INTERVAL,
                )
                .await
            }));
            tracing::info!(
                port = crate::beacon::BEACON_PORT,
                "UDP discovery beacon started"
            );
        }
        Err(e) => tracing::warn!(error = %e, "UDP discovery beacon unavailable"),
    }

    let mut tls_config = ServerTlsConfig::new().identity(identity);
    if let Some(combined) = build_peer_ca_pem(&peers_store) {
        tls_config = tls_config
            .client_ca_root(Certificate::from_pem(combined))
            .client_auth_optional(true);
        tracing::info!(
            "mTLS enabled: {} paired device(s) in trust store",
            peers_store.list().len()
        );
    } else {
        tracing::info!("no paired devices yet — mTLS disabled, token auth only");
    }

    let interceptor = auth_interceptor(peers_store.clone(), auth_token);

    tracing::info!(cert = %tls.cert_path.display(), "TLS enabled (self-signed); clients must trust this cert");
    tracing::info!(%addr, "FileService listening (TLS + mTLS cert auth + token fallback)");

    let router =
        Server::builder()
            .tls_config(tls_config)?
            .add_service(FileServiceServer::with_interceptor(
                service,
                interceptor.clone(),
            ));

    #[cfg(not(target_os = "android"))]
    let router = if enable_streaming {
        let capture = tokio::task::spawn_blocking(move || {
            nexus_stream::capture::ScreenCapture::new(fps as f64)
        })
        .await
        .map_err(|e| anyhow::anyhow!("capture init failed: {e}"))??;
        let (width, height) = capture.dimensions();
        let encoder = nexus_stream::encode::Encoder::with_quality(width, height, &quality)?;
        let injector = nexus_stream::inject::Injector::new()?;

        let stream_host = nexus_stream::host::run_stream_host(capture, encoder, injector).await?;
        let stream_svc = nexus_stream::host::StreamHostService::new(Arc::new(stream_host));

        tracing::info!(width, height, fps, quality, "screen streaming enabled");

        router.add_service(StreamServiceServer::with_interceptor(
            stream_svc,
            interceptor.clone(),
        ))
    } else {
        router
    };

    // A screen that something else encodes (ADR 0019): same port, same auth.
    let router = match phone_stream {
        Some(hub) => router.add_service(StreamServiceServer::with_interceptor(
            crate::phone_stream::PhoneStreamService::new(hub),
            interceptor.clone(),
        )),
        None => router,
    };

    // Streaming needs PipeWire/ffmpeg, which do not exist on Android (ADR 0017).
    #[cfg(target_os = "android")]
    let router = {
        let _ = (fps, &quality);
        if enable_streaming {
            anyhow::bail!("--enable-streaming is not supported on Android");
        }
        router
    };

    let served = match shutdown {
        Some(stop) => {
            router
                .serve_with_shutdown(addr, async {
                    let _ = stop.await;
                })
                .await
        }
        None => router.serve(addr).await,
    };
    // Stop the pairing listener and the beacon with the server.
    for t in tasks {
        t.abort();
    }
    served?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexus_proto::fs::v1::{
        delete_file_response, file_service_server::FileService, mkdir_file_response,
        rename_file_response, write_file_response, DeleteFileRequest, MkdirFileRequest,
        ReadFileRequest, RenameFileRequest, StatRequest, WriteFileChunk, WriteFileRequest,
    };
    use std::collections::BTreeMap;

    use nexus_common::TombstoneEntry;

    fn clock(pairs: &[(&str, u64)]) -> VectorClock {
        VectorClock(pairs.iter().map(|(d, c)| (d.to_string(), *c)).collect())
    }

    fn temp_store() -> std::sync::Arc<ClockStore> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "nexus-test-clocks-{}-{}.json",
            std::process::id(),
            n
        ));
        let _ = std::fs::remove_file(&path);
        std::sync::Arc::new(ClockStore::open(path).unwrap())
    }

    fn temp_tombstone_store() -> std::sync::Arc<TombstoneStore> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "nexus-test-tombstones-{}-{}.json",
            std::process::id(),
            n
        ));
        let _ = std::fs::remove_file(&path);
        std::sync::Arc::new(TombstoneStore::open(path).unwrap())
    }

    /// The production stack over a local directory, with throwaway state.
    type FileServiceImpl =
        crate::storage_service::StorageService<crate::synced::Synced<crate::local_fs::LocalFs>>;

    fn svc(root: &std::path::Path) -> FileServiceImpl {
        crate::storage_service::StorageService::new(crate::synced::Synced::new(
            crate::local_fs::LocalFs::new(root).unwrap(),
            temp_store(),
            temp_tombstone_store(),
            std::sync::Arc::new(tokio::sync::Mutex::new(())),
        ))
    }

    fn pclock(pairs: &[(&str, u64)]) -> Option<nexus_proto::fs::v1::VectorClock> {
        Some(nexus_proto::fs::v1::VectorClock {
            counters: pairs.iter().map(|(d, c)| (d.to_string(), *c)).collect(),
        })
    }

    fn write_req(
        path: &str,
        data: &[u8],
        clock: &[(&str, u64)],
        writer: &str,
    ) -> Request<WriteFileRequest> {
        Request::new(WriteFileRequest {
            path: path.to_string(),
            data: data.to_vec(),
            clock: pclock(clock),
            writer_device_id: writer.to_string(),
        })
    }

    fn rename_req(
        old_path: &str,
        new_path: &str,
        clock: &[(&str, u64)],
        writer: &str,
    ) -> Request<RenameFileRequest> {
        Request::new(RenameFileRequest {
            old_path: old_path.to_string(),
            new_path: new_path.to_string(),
            clock: pclock(clock),
            writer_device_id: writer.to_string(),
        })
    }

    fn delete_req(path: &str, clock: &[(&str, u64)], writer: &str) -> Request<DeleteFileRequest> {
        Request::new(DeleteFileRequest {
            path: path.to_string(),
            clock: pclock(clock),
            writer_device_id: writer.to_string(),
        })
    }

    fn mkdir_req(path: &str, clock: &[(&str, u64)], writer: &str) -> Request<MkdirFileRequest> {
        Request::new(MkdirFileRequest {
            path: path.to_string(),
            clock: pclock(clock),
            writer_device_id: writer.to_string(),
        })
    }

    fn conflict_files(dir: &std::path::Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".conflict-"))
            .collect()
    }

    // Test 1: client writes a new file; host reflects it; clock shows the
    // client's counter incremented.
    #[tokio::test]
    async fn test1_client_writes_new_file() {
        let dir = tempfile::tempdir().unwrap();
        let s = svc(dir.path());

        let resp = s
            .write_file(write_req("new.txt", b"hello", &[("dell", 1)], "dell"))
            .await
            .unwrap()
            .into_inner();

        assert_eq!(resp.result, write_file_response::Result::Applied as i32);
        assert_eq!(std::fs::read(dir.path().join("new.txt")).unwrap(), b"hello");
        assert_eq!(clock_from_proto(&resp.clock).get("dell"), 1);
        assert_eq!(s.clocks.get("new.txt").get("dell"), 1); // persisted
    }

    // Test 2: sequential edits (client, then host having seen it) — one clock
    // dominates the other, so NO conflict.
    #[tokio::test]
    async fn test2_sequential_edits_no_conflict() {
        let dir = tempfile::tempdir().unwrap();
        let s = svc(dir.path());

        let r1 = s
            .write_file(write_req("f.txt", b"v1", &[("dell", 1)], "dell"))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(r1.result, write_file_response::Result::Applied as i32);

        // host writes v2 on top of the client's version: {dell:1,host:1} dominates {dell:1}
        let r2 = s
            .write_file(write_req(
                "f.txt",
                b"v2",
                &[("dell", 1), ("host", 1)],
                "host",
            ))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(
            r2.result,
            write_file_response::Result::Applied as i32,
            "dominance must resolve cleanly, not as a conflict"
        );
        assert_eq!(std::fs::read(dir.path().join("f.txt")).unwrap(), b"v2");
        assert!(
            conflict_files(dir.path()).is_empty(),
            "no conflict file expected"
        );
    }

    // Test 3: genuine concurrent edit — host and client both advance from the
    // same base independently — IS detected as a conflict and keeps both.
    #[tokio::test]
    async fn test3_concurrent_edit_is_conflict() {
        let dir = tempfile::tempdir().unwrap();
        let s = svc(dir.path());

        // shared base from the client
        s.write_file(write_req("f.txt", b"base", &[("dell", 1)], "dell"))
            .await
            .unwrap();
        // host edits on top of base -> {dell:1, host:1}
        let rh = s
            .write_file(write_req(
                "f.txt",
                b"host-edit",
                &[("dell", 1), ("host", 1)],
                "host",
            ))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(rh.result, write_file_response::Result::Applied as i32);

        // client, NOT having seen the host edit, advances its own copy from base
        // -> {dell:2}; concurrent with {dell:1,host:1}
        let rc = s
            .write_file(write_req("f.txt", b"client-edit", &[("dell", 2)], "dell"))
            .await
            .unwrap()
            .into_inner();

        assert_eq!(
            rc.result,
            write_file_response::Result::Conflict as i32,
            "concurrent edit must be detected as a conflict"
        );
        assert!(!rc.conflict_path.is_empty());
        // original is untouched (still the host's version)
        assert_eq!(
            std::fs::read(dir.path().join("f.txt")).unwrap(),
            b"host-edit"
        );
        // the incoming version is preserved in the conflict copy
        assert_eq!(
            std::fs::read(dir.path().join(&rc.conflict_path)).unwrap(),
            b"client-edit"
        );
        // named for the writing device
        assert!(
            rc.conflict_path.contains(".conflict-dell-"),
            "unexpected conflict name: {}",
            rc.conflict_path
        );
    }

    // ADR 0007: Stat returns the file's current clock so a reading client can
    // sync before editing.
    #[tokio::test]
    async fn stat_returns_the_files_clock() {
        let dir = tempfile::tempdir().unwrap();
        let s = svc(dir.path());

        // A written file reports its stored clock.
        s.write_file(write_req("f.txt", b"hi", &[("dell", 3)], "dell"))
            .await
            .unwrap();
        let resp = s
            .stat(Request::new(StatRequest {
                path: "f.txt".to_string(),
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(resp.found);
        assert_eq!(clock_from_proto(&resp.clock).get("dell"), 3);

        // A file that exists but was never written through WriteFile has an
        // empty clock (so a single editor of it won't spuriously conflict).
        std::fs::write(dir.path().join("plain.txt"), b"x").unwrap();
        let r2 = s
            .stat(Request::new(StatRequest {
                path: "plain.txt".to_string(),
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(r2.found);
        assert_eq!(clock_from_proto(&r2.clock), VectorClock::new());
    }

    // ---- delete-vs-edit (ADR 0008) ------------------------------------------

    fn exists(dir: &std::path::Path, name: &str) -> bool {
        dir.join(name).exists()
    }

    // Clean delete: the deleter's clock dominates the file's -> file removed, a
    // tombstone is recorded.
    #[tokio::test]
    async fn delete_clean_records_tombstone() {
        let dir = tempfile::tempdir().unwrap();
        let s = svc(dir.path());
        s.write_file(write_req("f.txt", b"v1", &[("dell", 1)], "dell"))
            .await
            .unwrap();

        let r = s
            .delete_file(delete_req("f.txt", &[("dell", 2)], "dell"))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(r.result, delete_file_response::Result::Deleted as i32);
        assert!(!exists(dir.path(), "f.txt"), "file should be gone");
        assert_eq!(
            s.tombstones.get("f.txt").get("dell"),
            2,
            "tombstone recorded"
        );
        assert_eq!(
            s.clocks.get("f.txt"),
            VectorClock::new(),
            "live clock cleared"
        );
    }

    // Stale delete: the delete clock is dominated by the file's current clock
    // (the deleter never saw the latest edit) -> ignored, file kept.
    #[tokio::test]
    async fn delete_stale_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let s = svc(dir.path());
        s.write_file(write_req("f.txt", b"v1", &[("dell", 1)], "dell"))
            .await
            .unwrap();
        s.write_file(write_req("f.txt", b"v2", &[("dell", 2)], "dell"))
            .await
            .unwrap();

        let r = s
            .delete_file(delete_req("f.txt", &[("dell", 1)], "dell"))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(r.result, delete_file_response::Result::Stale as i32);
        assert!(
            exists(dir.path(), "f.txt"),
            "stale delete must not remove the file"
        );
    }

    // Concurrent delete-vs-edit (delete arrives): the file has an edit the
    // deleter never saw -> CONFLICT, file KEPT (the edit wins).
    #[tokio::test]
    async fn delete_concurrent_with_edit_keeps_file() {
        let dir = tempfile::tempdir().unwrap();
        let s = svc(dir.path());
        s.write_file(write_req("f.txt", b"v1", &[("dell", 1)], "dell"))
            .await
            .unwrap();
        // dell edits again -> host at {dell:2}
        s.write_file(write_req("f.txt", b"v2", &[("dell", 2)], "dell"))
            .await
            .unwrap();
        // phone deletes based on its stale view {dell:1} -> {dell:1, phone:1},
        // concurrent with {dell:2}
        let r = s
            .delete_file(delete_req("f.txt", &[("dell", 1), ("phone", 1)], "phone"))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(r.result, delete_file_response::Result::Conflict as i32);
        assert!(
            exists(dir.path(), "f.txt"),
            "concurrent edit must be preserved"
        );
        assert_eq!(std::fs::read(dir.path().join("f.txt")).unwrap(), b"v2");
        assert_eq!(
            s.tombstones.get("f.txt"),
            VectorClock::new(),
            "no tombstone on conflict"
        );
    }

    // Concurrent edit-vs-delete (edit arrives after a tombstone): resurrect the
    // file with the edited content, CONFLICT.
    #[tokio::test]
    async fn write_concurrent_with_tombstone_resurrects() {
        let dir = tempfile::tempdir().unwrap();
        let s = svc(dir.path());
        s.write_file(write_req("f.txt", b"v1", &[("dell", 1)], "dell"))
            .await
            .unwrap();
        s.delete_file(delete_req("f.txt", &[("dell", 2)], "dell"))
            .await
            .unwrap();
        assert!(!exists(dir.path(), "f.txt"));

        // phone edits from its stale view {dell:1} -> {dell:1, phone:1},
        // concurrent with the tombstone {dell:2}
        let r = s
            .write_file(write_req(
                "f.txt",
                b"phone-edit",
                &[("dell", 1), ("phone", 1)],
                "phone",
            ))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(r.result, write_file_response::Result::Conflict as i32);
        assert!(
            exists(dir.path(), "f.txt"),
            "edit should resurrect the file"
        );
        assert_eq!(
            std::fs::read(dir.path().join("f.txt")).unwrap(),
            b"phone-edit"
        );
        assert_eq!(
            s.tombstones.get("f.txt"),
            VectorClock::new(),
            "tombstone cleared"
        );
    }

    // Intentional resurrect: an edit that dominates the tombstone (the writer
    // saw the delete and writes anyway) recreates the file, no conflict.
    #[tokio::test]
    async fn write_dominating_tombstone_resurrects_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let s = svc(dir.path());
        s.write_file(write_req("f.txt", b"v1", &[("dell", 1)], "dell"))
            .await
            .unwrap();
        s.delete_file(delete_req("f.txt", &[("dell", 2)], "dell"))
            .await
            .unwrap();
        let r = s
            .write_file(write_req("f.txt", b"recreated", &[("dell", 3)], "dell"))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(r.result, write_file_response::Result::Applied as i32);
        assert!(exists(dir.path(), "f.txt"));
        assert_eq!(s.tombstones.get("f.txt"), VectorClock::new());
    }

    // A stale write to a deleted file (predates the delete) stays dead.
    #[tokio::test]
    async fn write_stale_to_tombstone_stays_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let s = svc(dir.path());
        s.write_file(write_req("f.txt", b"v1", &[("dell", 1)], "dell"))
            .await
            .unwrap();
        s.delete_file(delete_req("f.txt", &[("dell", 2)], "dell"))
            .await
            .unwrap();
        let r = s
            .write_file(write_req("f.txt", b"stale", &[("dell", 1)], "dell"))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(r.result, write_file_response::Result::Stale as i32);
        assert!(
            !exists(dir.path(), "f.txt"),
            "stale write must not resurrect"
        );
    }

    // A delete that escapes the served root must be rejected as permission_denied,
    // not masked as NOT_FOUND.
    #[tokio::test]
    async fn delete_rejects_path_escape() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("share");
        std::fs::create_dir(&root).unwrap();
        // a real file just outside the served root
        std::fs::write(parent.path().join("secret.txt"), b"s").unwrap();
        let s = svc(&root);

        let err = s
            .delete_file(delete_req("../secret.txt", &[("dell", 1)], "dell"))
            .await
            .unwrap_err();
        assert_eq!(
            err.code(),
            tonic::Code::PermissionDenied,
            "path escape must be denied, not reported NOT_FOUND"
        );
        assert!(
            parent.path().join("secret.txt").exists(),
            "the outside file must be untouched"
        );
    }

    // ---- rename / move (ADR 0009) --------------------------------------------

    // Simple same-directory rename: content + clock survive intact.
    #[tokio::test]
    async fn rename_same_directory_preserves_clock_and_content() {
        let dir = tempfile::tempdir().unwrap();
        let s = svc(dir.path());

        s.write_file(write_req("old.txt", b"hello", &[("dell", 1)], "dell"))
            .await
            .unwrap();

        let r = s
            .rename_file(rename_req("old.txt", "new.txt", &[("dell", 2)], "dell"))
            .await
            .unwrap()
            .into_inner();

        assert_eq!(r.result, rename_file_response::Result::Renamed as i32);
        // Content is at the new path
        assert!(exists(dir.path(), "new.txt"));
        assert!(!exists(dir.path(), "old.txt"));
        assert_eq!(std::fs::read(dir.path().join("new.txt")).unwrap(), b"hello");
        // Clock moved to new path
        assert_eq!(s.clocks.get("new.txt").get("dell"), 2);
        assert_eq!(s.clocks.get("old.txt"), VectorClock::new());
    }

    // Cross-directory move: same guarantees.
    #[tokio::test]
    async fn rename_cross_directory_moves_clock_and_content() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("subdir")).unwrap();
        let s = svc(dir.path());

        s.write_file(write_req("old.txt", b"cross-dir", &[("dell", 1)], "dell"))
            .await
            .unwrap();

        let r = s
            .rename_file(rename_req(
                "old.txt",
                "subdir/moved.txt",
                &[("dell", 2)],
                "dell",
            ))
            .await
            .unwrap()
            .into_inner();

        assert_eq!(r.result, rename_file_response::Result::Renamed as i32);
        assert!(!exists(dir.path(), "old.txt"));
        assert!(exists(dir.path(), "subdir/moved.txt"));
        assert_eq!(
            std::fs::read(dir.path().join("subdir/moved.txt")).unwrap(),
            b"cross-dir"
        );
        assert_eq!(s.clocks.get("subdir/moved.txt").get("dell"), 2);
        assert_eq!(s.clocks.get("old.txt"), VectorClock::new());
    }

    // Rename of a non-existent file returns NOT_FOUND.
    #[tokio::test]
    async fn rename_nonexistent_returns_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let s = svc(dir.path());

        let r = s
            .rename_file(rename_req(
                "nonexistent.txt",
                "new.txt",
                &[("dell", 1)],
                "dell",
            ))
            .await
            .unwrap()
            .into_inner();

        assert_eq!(r.result, rename_file_response::Result::NotFound as i32);
        assert!(!exists(dir.path(), "new.txt"));
    }

    // Rename stale: the old path has a newer edit the renaming device hasn't seen.
    // The rename is rejected (STALE) and the file stays at old_path.
    #[tokio::test]
    async fn rename_stale_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let s = svc(dir.path());

        s.write_file(write_req("f.txt", b"v1", &[("dell", 1)], "dell"))
            .await
            .unwrap();
        // Another edit advances the clock
        s.write_file(write_req("f.txt", b"v2", &[("dell", 2)], "dell"))
            .await
            .unwrap();

        // Rename with a stale clock — the file already moved to {dell:2}
        let r = s
            .rename_file(rename_req("f.txt", "renamed.txt", &[("dell", 1)], "dell"))
            .await
            .unwrap()
            .into_inner();

        assert_eq!(r.result, rename_file_response::Result::Stale as i32);
        assert!(exists(dir.path(), "f.txt"), "file stays at old path");
        assert!(!exists(dir.path(), "renamed.txt"), "rename did not happen");
        assert_eq!(std::fs::read(dir.path().join("f.txt")).unwrap(), b"v2");
    }

    // Rename of a deleted file: old path is tombstoned, rename is stale.
    #[tokio::test]
    async fn rename_of_deleted_file_is_stale() {
        let dir = tempfile::tempdir().unwrap();
        let s = svc(dir.path());

        s.write_file(write_req("f.txt", b"v1", &[("dell", 1)], "dell"))
            .await
            .unwrap();
        s.delete_file(delete_req("f.txt", &[("dell", 2)], "dell"))
            .await
            .unwrap();

        // Try to rename the deleted file
        let r = s
            .rename_file(rename_req("f.txt", "renamed.txt", &[("dell", 1)], "dell"))
            .await
            .unwrap()
            .into_inner();

        assert_eq!(r.result, rename_file_response::Result::Stale as i32);
        assert!(!exists(dir.path(), "renamed.txt"));
    }

    // -----------------------------------------------------------------------
    // GC tests T1–T5 (ADR 0011)
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn t1_ttl_evicts_old_tombstone() {
        let dir = tempfile::tempdir().unwrap();
        let _tombstones = temp_tombstone_store();
        let clocks = temp_store();
        let write_lock = Arc::new(tokio::sync::Mutex::new(()));

        // Create tombstones with non-empty clocks so we can distinguish
        // "not found" from "found with empty clock".
        let mut raw = BTreeMap::new();
        raw.insert(
            "old.txt".to_string(),
            TombstoneEntry {
                clock: clock(&[("dell", 1)]),
                created_at: 1,
            },
        );
        raw.insert(
            "old2.txt".to_string(),
            TombstoneEntry {
                clock: clock(&[("dell", 1)]),
                created_at: 0,
            },
        );
        let store_dir = tempfile::tempdir().unwrap();
        let store_path = store_dir.path().join("tombstones.json");
        let json = serde_json::to_string_pretty(&raw).unwrap();
        std::fs::write(&store_path, &json).unwrap();
        let ts = TombstoneStore::open(store_path).unwrap();

        let config = GcConfig {
            interval: std::time::Duration::from_secs(3600),
            tombstone_ttl: std::time::Duration::from_secs(1),
            max_entries: 50000,
        };
        gc_sweep(
            &crate::local_fs::LocalFs::new(dir.path()).unwrap(),
            &clocks,
            &ts,
            &write_lock,
            &config,
            100,
        )
        .await
        .unwrap();

        // "old.txt" (created_at=1) past TTL → removed
        assert_eq!(ts.len(), 1, "only old2.txt should remain");
        assert!(
            ts.entries().iter().any(|(k, _)| k == "old2.txt"),
            "old2.txt should be kept"
        );
    }

    #[tokio::test]
    async fn t2_live_file_clock_entry_not_removed() {
        let dir = tempfile::tempdir().unwrap();
        let clocks = temp_store();
        let tombstones = temp_tombstone_store();
        let write_lock = Arc::new(tokio::sync::Mutex::new(()));

        // Create a real file and a clock entry for it.
        std::fs::write(dir.path().join("live.txt"), b"hello").unwrap();
        clocks.put("live.txt", clock(&[("dell", 1)])).unwrap();

        let config = GcConfig {
            interval: std::time::Duration::from_secs(3600),
            tombstone_ttl: std::time::Duration::from_secs(1),
            max_entries: 0, // aggressive cap
        };
        gc_sweep(
            &crate::local_fs::LocalFs::new(dir.path()).unwrap(),
            &clocks,
            &tombstones,
            &write_lock,
            &config,
            100,
        )
        .await
        .unwrap();

        // Live file's clock entry MUST be preserved.
        assert_eq!(clocks.get("live.txt").get("dell"), 1);
    }

    #[tokio::test]
    async fn t3_hard_cap_evicts_oldest_tombstones() {
        let dir = tempfile::tempdir().unwrap();
        let _tombstones = temp_tombstone_store();
        let clocks = temp_store();
        let write_lock = Arc::new(tokio::sync::Mutex::new(()));

        // Create a tombstone store with entries directly.
        let store_dir = tempfile::tempdir().unwrap();
        let store_path = store_dir.path().join("tombstones.json");
        let mut raw = BTreeMap::new();
        // Entry A: created_at = 1 (oldest)
        raw.insert(
            "a.txt".to_string(),
            TombstoneEntry {
                clock: clock(&[("dell", 1)]),
                created_at: 1,
            },
        );
        // Entry B: created_at = 2
        raw.insert(
            "b.txt".to_string(),
            TombstoneEntry {
                clock: clock(&[("dell", 1)]),
                created_at: 2,
            },
        );
        let json = serde_json::to_string_pretty(&raw).unwrap();
        std::fs::write(&store_path, &json).unwrap();
        let ts = TombstoneStore::open(store_path.clone()).unwrap();

        // Cap at 1 entry — should evict the oldest (a.txt).
        let config = GcConfig {
            interval: std::time::Duration::from_secs(3600),
            tombstone_ttl: std::time::Duration::from_secs(9999), // no TTL eviction
            max_entries: 1,
        };
        gc_sweep(
            &crate::local_fs::LocalFs::new(dir.path()).unwrap(),
            &clocks,
            &ts,
            &write_lock,
            &config,
            100,
        )
        .await
        .unwrap();

        assert_eq!(ts.len(), 1, "only 1 entry should remain after cap eviction");
        assert!(
            ts.entries().iter().any(|(k, _)| k == "b.txt"),
            "b.txt should be kept"
        );
    }

    #[tokio::test]
    async fn t4_hard_cap_does_not_evict_live_clock_entries() {
        let dir = tempfile::tempdir().unwrap();
        let clocks = temp_store();
        let tombstones = temp_tombstone_store();
        let write_lock = Arc::new(tokio::sync::Mutex::new(()));

        // Create live files with clock entries.
        for i in 0..5 {
            let name = format!("live{i}.txt");
            std::fs::write(dir.path().join(&name), b"data").unwrap();
            clocks.put(&name, clock(&[("dell", 1)])).unwrap();
        }

        // Cap at 2 — should NOT evict live entries, just log a warning.
        let config = GcConfig {
            interval: std::time::Duration::from_secs(3600),
            tombstone_ttl: std::time::Duration::from_secs(1),
            max_entries: 2,
        };
        gc_sweep(
            &crate::local_fs::LocalFs::new(dir.path()).unwrap(),
            &clocks,
            &tombstones,
            &write_lock,
            &config,
            100,
        )
        .await
        .unwrap();

        // All live entries still present.
        for i in 0..5 {
            let name = format!("live{i}.txt");
            assert_eq!(
                clocks.get(&name).get("dell"),
                1,
                "{name} should be preserved"
            );
        }
    }

    /// GC works the same over a SAF tree: a clock for a file that is gone is removed,
    /// a clock for a file that is still there is kept.
    #[tokio::test]
    async fn gc_sweeps_a_saf_backend() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("live.txt"), b"x").unwrap();
        let cache = tempfile::tempdir().unwrap();
        let backend = crate::saf_backend::SafBackend::new(
            crate::saf_backend::fake::DirSaf::new(dir.path()),
            cache.path(),
        );
        let clocks = temp_store();
        clocks.put("live.txt", clock(&[("a", 1)])).unwrap();
        clocks.put("gone.txt", clock(&[("a", 1)])).unwrap();
        let ts = temp_tombstone_store();
        let write_lock = Arc::new(tokio::sync::Mutex::new(()));
        let config = GcConfig {
            interval: std::time::Duration::from_secs(1),
            tombstone_ttl: std::time::Duration::from_secs(10),
            max_entries: 1000,
        };

        gc_sweep(&backend, &clocks, &ts, &write_lock, &config, 100)
            .await
            .unwrap();

        assert!(clocks.contains("live.txt"));
        assert!(!clocks.contains("gone.txt"));
    }

    #[tokio::test]
    async fn t5_gc_skips_contested_entries() {
        let dir = tempfile::tempdir().unwrap();
        let clocks = temp_store();
        let _tombstones = temp_tombstone_store();
        let write_lock = Arc::new(tokio::sync::Mutex::new(()));

        // Create a tombstone past TTL.
        let store_dir = tempfile::tempdir().unwrap();
        let store_path = store_dir.path().join("tombstones.json");
        let mut raw = BTreeMap::new();
        raw.insert(
            "contested.txt".to_string(),
            TombstoneEntry {
                clock: clock(&[("dell", 1)]),
                created_at: 1,
            },
        );
        let json = serde_json::to_string_pretty(&raw).unwrap();
        std::fs::write(&store_path, &json).unwrap();
        let ts = TombstoneStore::open(store_path).unwrap();

        // Hold the write_lock so GC can't acquire it.
        let _guard = write_lock.lock().await;

        let config = GcConfig {
            interval: std::time::Duration::from_secs(3600),
            tombstone_ttl: std::time::Duration::from_secs(1),
            max_entries: 50000,
        };
        gc_sweep(
            &crate::local_fs::LocalFs::new(dir.path()).unwrap(),
            &clocks,
            &ts,
            &write_lock,
            &config,
            100,
        )
        .await
        .unwrap();

        // The contested entry was NOT removed (lock was held).
        assert_eq!(ts.len(), 1, "contested entry should not be removed");
    }

    #[tokio::test]
    async fn t11_mtls_integration() {
        // Install the ring crypto provider for rustls (required in 0.23.41+).
        let _ = rustls::crypto::ring::default_provider().install_default();

        let tmp = tempfile::tempdir().unwrap();
        let serve_dir = tmp.path().join("serve");
        std::fs::create_dir_all(&serve_dir).unwrap();

        // Generate self-signed TLS identities with unique Common Names so the
        // rustls WebPkiClientVerifier correctly rejects unpaired certs at the
        // TLS layer instead of conflating them via rcgen's default Subject DN.
        let server_id = nexus_common::DeviceId(uuid::Uuid::new_v4());
        let paired_id = nexus_common::DeviceId(uuid::Uuid::new_v4());
        let unpaired_id = nexus_common::DeviceId(uuid::Uuid::new_v4());

        let gen = |cn: &str, sans: Vec<String>| {
            let key_pair = rcgen::KeyPair::generate().unwrap();
            let mut params = rcgen::CertificateParams::new(sans).unwrap();
            params
                .distinguished_name
                .push(rcgen::DnType::CommonName, cn);
            let cert = params.self_signed(&key_pair).unwrap();
            rcgen::CertifiedKey { cert, key_pair }
        };
        let server = gen(
            "server",
            vec![
                "localhost".into(),
                "127.0.0.1".into(),
                server_id.to_string(),
            ],
        );
        let paired = gen(
            &paired_id.to_string(),
            vec![
                "localhost".into(),
                "127.0.0.1".into(),
                paired_id.to_string(),
            ],
        );
        let unpaired = gen(
            &unpaired_id.to_string(),
            vec![
                "localhost".into(),
                "127.0.0.1".into(),
                unpaired_id.to_string(),
            ],
        );

        let server_cert_pem = server.cert.pem();
        let server_key_pem = server.key_pair.serialize_pem();
        let paired_cert_pem = paired.cert.pem();
        let paired_key_pem = paired.key_pair.serialize_pem();
        let unpaired_cert_pem = unpaired.cert.pem();
        let unpaired_key_pem = unpaired.key_pair.serialize_pem();

        // PeersStore with only the paired device.
        let peers = Arc::new(crate::pairing::PeersStore::open_in(tmp.path()).unwrap());
        peers
            .add(&paired_id, paired_cert_pem.clone(), "paired-device".into())
            .unwrap();

        // Server TLS config — mirrors production logic in run().
        let ca_pem = build_peer_ca_pem(&peers).unwrap();
        let tls_config = ServerTlsConfig::new()
            .identity(Identity::from_pem(&server_cert_pem, &server_key_pem))
            .client_ca_root(Certificate::from_pem(ca_pem))
            .client_auth_optional(true);

        let auth_token = "test-token-12345";

        // The production interceptor itself, not a copy.
        let interceptor = auth_interceptor(peers.clone(), auth_token);

        // Bind a TCP listener before spawning the server so the port is
        // reserved atomically — eliminates the TOCTOU race between probing
        // for a free port and the server binding it.
        let std_listener =
            std::net::TcpListener::bind("127.0.0.1:0").expect("binding test listener");
        std_listener
            .set_nonblocking(true)
            .expect("setting non-blocking");
        let port = std_listener
            .local_addr()
            .expect("getting local addr")
            .port();
        let tokio_listener =
            tokio::net::TcpListener::from_std(std_listener).expect("converting to tokio listener");
        let incoming = tokio_stream::wrappers::TcpListenerStream::new(tokio_listener);

        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let svc = svc(&serve_dir);

        let server_handle = tokio::spawn(async move {
            Server::builder()
                .tls_config(tls_config)
                .unwrap()
                .add_service(FileServiceServer::with_interceptor(svc, interceptor))
                .serve_with_incoming_shutdown(incoming, async {
                    shutdown_rx.await.ok();
                })
                .await
        });

        let server_addr = format!("https://127.0.0.1:{port}");

        use tonic::transport::{Channel, ClientTlsConfig};

        // ── Case (a): paired client cert → authenticated ──
        let channel = Channel::from_shared(server_addr.clone())
            .unwrap()
            .tls_config(
                ClientTlsConfig::new()
                    .ca_certificate(Certificate::from_pem(server_cert_pem.clone()))
                    .identity(Identity::from_pem(&paired_cert_pem, &paired_key_pem))
                    .domain_name("localhost"),
            )
            .unwrap()
            .connect()
            .await;
        assert!(
            channel.is_ok(),
            "case (a): paired cert should authenticate at TLS layer"
        );
        let mut client =
            nexus_proto::fs::v1::file_service_client::FileServiceClient::new(channel.unwrap());
        let stat = client
            .stat(Request::new(nexus_proto::fs::v1::StatRequest {
                path: "/".to_string(),
            }))
            .await;
        assert!(
            stat.is_ok(),
            "case (a): stat should succeed with trusted cert"
        );

        // ── Case (b): unpaired client cert → rejected by interceptor ──
        let channel = Channel::from_shared(server_addr.clone())
            .unwrap()
            .tls_config(
                ClientTlsConfig::new()
                    .ca_certificate(Certificate::from_pem(server_cert_pem.clone()))
                    .identity(Identity::from_pem(&unpaired_cert_pem, &unpaired_key_pem))
                    .domain_name("localhost"),
            )
            .unwrap()
            .connect()
            .await;
        assert!(
            channel.is_ok(),
            "case (b): unpaired cert should connect (client_auth_optional)"
        );
        let mut client =
            nexus_proto::fs::v1::file_service_client::FileServiceClient::new(channel.unwrap());
        let stat = client
            .stat(Request::new(nexus_proto::fs::v1::StatRequest {
                path: "/".to_string(),
            }))
            .await;
        assert!(
            stat.is_err(),
            "case (b): stat should fail for unpaired cert (interceptor rejects)"
        );

        // ── Case (c): no client cert + valid token → token auth succeeds ──
        let channel = Channel::from_shared(server_addr.clone())
            .unwrap()
            .tls_config(
                ClientTlsConfig::new()
                    .ca_certificate(Certificate::from_pem(server_cert_pem))
                    .domain_name("localhost"),
            )
            .unwrap()
            .connect()
            .await;
        assert!(
            channel.is_ok(),
            "case (c): no cert should connect (client_auth_optional)"
        );
        let mut client =
            nexus_proto::fs::v1::file_service_client::FileServiceClient::new(channel.unwrap());
        let mut req = Request::new(nexus_proto::fs::v1::StatRequest {
            path: "/".to_string(),
        });
        req.metadata_mut().insert(
            AUTH_HEADER,
            auth_token
                .parse::<tonic::metadata::MetadataValue<_>>()
                .unwrap(),
        );
        let stat = client.stat(req).await;
        assert!(
            stat.is_ok(),
            "case (c): stat with valid token should succeed"
        );

        // Clean shutdown.
        shutdown_tx.send(()).unwrap();
        server_handle.await.unwrap().unwrap();
    }

    // ── ADR 0016: Directory conflict detection ────────────────────────────

    #[tokio::test]
    async fn t6_concurrent_mkdir_merges() {
        let dir = tempfile::tempdir().unwrap();
        let s = svc(dir.path());

        // Create the parent dir first.
        std::fs::create_dir(dir.path().join("shared")).unwrap();

        // Dev A creates a directory and puts a file in it.
        let r1 = s
            .mkdir_file(mkdir_req("shared/foo", &[("dev-a", 1)], "dev-a"))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(r1.result, mkdir_file_response::Result::Applied as i32);
        std::fs::write(dir.path().join("shared/foo/a.txt"), b"a").unwrap();

        // Dev B concurrently creates the same path. A directory has no
        // content of its own, so the two creations merge (ADR 0016) and the
        // existing contents stay in place.
        let r2 = s
            .mkdir_file(mkdir_req("shared/foo", &[("dev-b", 1)], "dev-b"))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(r2.result, mkdir_file_response::Result::Applied as i32);
        assert!(r2.conflict_path.is_empty(), "nothing is moved aside");
        assert!(dir.path().join("shared/foo/a.txt").is_file());
        let entries = std::fs::read_dir(dir.path().join("shared"))
            .unwrap()
            .count();
        assert_eq!(entries, 1, "no .conflict copy may appear");
    }

    #[tokio::test]
    async fn t6_write_into_deleted_directory() {
        let dir = tempfile::tempdir().unwrap();
        let s = svc(dir.path());

        // Create a file inside a subdirectory.
        std::fs::create_dir_all(dir.path().join("work")).unwrap();
        s.write_file(write_req(
            "work/report.txt",
            b"report",
            &[("dev-a", 1)],
            "dev-a",
        ))
        .await
        .unwrap();

        // Tombstone the parent directory and remove it from disk (simulates
        // a remote delete that created a tombstone for "work").
        s.tombstones.put("work", clock(&[("dev-a", 2)])).unwrap();
        std::fs::remove_dir_all(dir.path().join("work")).unwrap();

        // Write a new file under the tombstoned parent — should recreate
        // the directory transparently (write wins, ADR 0016).
        let resp = s
            .write_file(write_req(
                "work/new.txt",
                b"new data",
                &[("dev-a", 3)],
                "dev-a",
            ))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.result, write_file_response::Result::Applied as i32);

        // Directory was recreated, file exists.
        assert!(dir.path().join("work").is_dir());
        assert_eq!(
            std::fs::read(dir.path().join("work/new.txt")).unwrap(),
            b"new data"
        );
        // Tombstone is NOT removed (it remains as a record of the deletion).
        assert!(
            !s.tombstones.get("work").0.is_empty(),
            "parent tombstone must remain"
        );
    }

    // ── #29: Large file streaming write integration test ──────────────────

    #[tokio::test]
    async fn t29_large_file_streaming_write_integration() {
        let tmp = tempfile::tempdir().unwrap();
        let serve_dir = tmp.path().join("serve");
        std::fs::create_dir_all(&serve_dir).unwrap();

        // Generate 5 MB of deterministic data.
        let data_size = 5 * 1024 * 1024;
        let data: Vec<u8> = (0..data_size).map(|i| (i % 256) as u8).collect();

        // Compute expected sha256.
        let expected_hash = {
            use sha2::{Digest, Sha256};
            let mut hasher = Sha256::new();
            hasher.update(&data);
            format!("{:x}", hasher.finalize())
        };

        // Bind a TCP listener before spawning the server so the port is
        // reserved atomically — eliminates the TOCTOU race between probing
        // for a free port and the server binding it.
        let std_listener =
            std::net::TcpListener::bind("127.0.0.1:0").expect("binding test listener");
        std_listener
            .set_nonblocking(true)
            .expect("setting non-blocking");
        let port = std_listener
            .local_addr()
            .expect("getting local addr")
            .port();
        let tokio_listener =
            tokio::net::TcpListener::from_std(std_listener).expect("converting to tokio listener");
        let incoming = tokio_stream::wrappers::TcpListenerStream::new(tokio_listener);

        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let svc = svc(&serve_dir);

        let server_handle = tokio::spawn(async move {
            tonic::transport::Server::builder()
                .add_service(FileServiceServer::new(svc))
                .serve_with_incoming_shutdown(incoming, async {
                    shutdown_rx.await.ok();
                })
                .await
        });

        let server_addr = format!("http://127.0.0.1:{port}");

        use nexus_proto::fs::v1::file_service_client::FileServiceClient;
        use tonic::transport::Channel;

        let channel = Channel::from_shared(server_addr)
            .unwrap()
            .connect()
            .await
            .unwrap();
        let mut client = FileServiceClient::new(channel);

        // Stream 5 MB through WriteFileStream.
        let chunk_size: usize = 64 * 1024;
        let (tx, rx) = tokio::sync::mpsc::channel::<WriteFileChunk>(100);
        let mut sent_chunks = 0u64;
        let mut offset = 0usize;

        // First chunk carries metadata.
        let end = std::cmp::min(offset + chunk_size, data.len());
        tx.send(WriteFileChunk {
            path: "large.bin".to_string(),
            clock: Some(nexus_proto::fs::v1::VectorClock {
                counters: [("test-device".to_string(), 1)].into_iter().collect(),
            }),
            writer_device_id: "test-device".to_string(),
            data: data[offset..end].to_vec(),
        })
        .await
        .unwrap();
        sent_chunks += 1;
        offset = end;

        while offset < data.len() {
            let end = std::cmp::min(offset + chunk_size, data.len());
            tx.send(WriteFileChunk {
                path: String::new(),
                clock: None,
                writer_device_id: String::new(),
                data: data[offset..end].to_vec(),
            })
            .await
            .unwrap();
            sent_chunks += 1;
            offset = end;
        }
        drop(tx);

        let stream = tokio_stream::wrappers::ReceiverStream::new(rx);
        let resp = client
            .write_file_stream(tonic::Request::new(stream))
            .await
            .unwrap();
        let inner = resp.into_inner();

        // Verify response.
        assert_eq!(inner.result, write_file_response::Result::Applied as i32);
        assert!(
            sent_chunks >= 80,
            "expected at least 80 chunks (5 MB / 64 KB), got {sent_chunks}"
        );
        assert_eq!(
            inner
                .clock
                .as_ref()
                .unwrap()
                .counters
                .get("test-device")
                .copied()
                .unwrap_or(0),
            1,
            "clock must show 1 write session for test-device"
        );

        // Verify sha256 of written file matches original.
        let written = std::fs::read(serve_dir.join("large.bin")).unwrap();
        let written_hash = {
            use sha2::{Digest, Sha256};
            let mut hasher = Sha256::new();
            hasher.update(&written);
            format!("{:x}", hasher.finalize())
        };
        assert_eq!(
            written_hash, expected_hash,
            "sha256 mismatch between source data and written file"
        );

        // Round-trip: read back via ReadFile RPC and verify identical bytes.
        let mut read_stream = client
            .read_file(tonic::Request::new(ReadFileRequest {
                path: "large.bin".to_string(),
                offset: 0,
                length: data_size as u64,
            }))
            .await
            .unwrap()
            .into_inner();

        let mut read_back = Vec::new();
        while let Some(chunk) = read_stream.message().await.unwrap() {
            read_back.extend_from_slice(&chunk.data);
        }
        assert_eq!(read_back.len(), data.len(), "round-trip length mismatch");
        assert_eq!(read_back, data, "round-trip content mismatch");

        // Clean shutdown.
        shutdown_tx.send(()).unwrap();
        server_handle.await.unwrap().unwrap();
    }

    /// Serves `svc` on a loopback port and returns a connected client. The
    /// server task ends with the test's runtime.
    async fn serve_loopback(
        svc: FileServiceImpl,
    ) -> nexus_proto::fs::v1::file_service_client::FileServiceClient<tonic::transport::Channel>
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("binding test listener");
        let addr = listener.local_addr().expect("getting local addr");
        let incoming = tokio_stream::wrappers::TcpListenerStream::new(listener);
        tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(FileServiceServer::new(svc))
                .serve_with_incoming(incoming),
        );
        nexus_proto::fs::v1::file_service_client::FileServiceClient::connect(format!(
            "http://{addr}"
        ))
        .await
        .expect("connecting to test server")
    }

    /// The chunks the client sends for `data`: metadata on the first, and a
    /// single data-less metadata chunk for an empty file.
    fn stream_chunks(path: &str, data: &[u8], device: &str) -> Vec<WriteFileChunk> {
        let mut pieces: Vec<Vec<u8>> = data.chunks(CHUNK_SIZE).map(<[u8]>::to_vec).collect();
        if pieces.is_empty() {
            pieces.push(Vec::new());
        }
        pieces
            .into_iter()
            .enumerate()
            .map(|(i, data)| WriteFileChunk {
                path: if i == 0 {
                    path.to_string()
                } else {
                    String::new()
                },
                clock: if i == 0 { pclock(&[(device, 1)]) } else { None },
                writer_device_id: if i == 0 {
                    device.to_string()
                } else {
                    String::new()
                },
                data,
            })
            .collect()
    }

    #[tokio::test]
    async fn streaming_write_with_partial_final_chunk_is_byte_exact() {
        let tmp = tempfile::tempdir().unwrap();
        let mut client = serve_loopback(svc(tmp.path())).await;
        // Over tonic's 4 MB message limit, and not a multiple of CHUNK_SIZE.
        let data: Vec<u8> = (0..5 * 1024 * 1024 + 123)
            .map(|i| (i % 251) as u8)
            .collect();
        let chunks = stream_chunks("odd.bin", &data, "a");
        assert_eq!(chunks.last().unwrap().data.len(), 123);

        let resp = client
            .write_file_stream(tokio_stream::iter(chunks))
            .await
            .unwrap()
            .into_inner();

        assert_eq!(resp.result, write_file_response::Result::Applied as i32);
        assert!(std::fs::read(tmp.path().join("odd.bin")).unwrap() == data);
    }

    #[tokio::test]
    async fn streaming_write_of_empty_file() {
        let tmp = tempfile::tempdir().unwrap();
        let mut client = serve_loopback(svc(tmp.path())).await;

        let resp = client
            .write_file_stream(tokio_stream::iter(stream_chunks("empty.bin", &[], "a")))
            .await
            .unwrap()
            .into_inner();

        assert_eq!(resp.result, write_file_response::Result::Applied as i32);
        let meta = std::fs::metadata(tmp.path().join("empty.bin")).unwrap();
        assert!(meta.is_file());
        assert_eq!(meta.len(), 0);
    }

    #[tokio::test]
    async fn concurrent_streaming_writes_keep_both() {
        let tmp = tempfile::tempdir().unwrap();
        let mut first = serve_loopback(svc(tmp.path())).await;
        let mut second = first.clone();
        let data_a = vec![b'a'; 5 * 1024 * 1024 + 1];
        let data_b = vec![b'b'; 5 * 1024 * 1024 + 2];

        let (a, b) = tokio::join!(
            first.write_file_stream(tokio_stream::iter(stream_chunks("f.bin", &data_a, "a"))),
            second.write_file_stream(tokio_stream::iter(stream_chunks("f.bin", &data_b, "b"))),
        );
        let (a, b) = (a.unwrap().into_inner(), b.unwrap().into_inner());

        // Whichever commits first is applied; the other becomes a conflict copy.
        let applied = write_file_response::Result::Applied as i32;
        let conflict = write_file_response::Result::Conflict as i32;
        let (loser, kept, copied) = if a.result == applied {
            assert_eq!(b.result, conflict);
            (b, data_a, data_b)
        } else {
            assert_eq!((a.result, b.result), (conflict, applied));
            (a, data_b, data_a)
        };
        assert!(std::fs::read(tmp.path().join("f.bin")).unwrap() == kept);
        assert!(std::fs::read(tmp.path().join(&loser.conflict_path)).unwrap() == copied);
        // No temp files left behind: only the original and the conflict copy.
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 2);
    }
}
