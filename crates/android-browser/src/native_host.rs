//! The first real native entry point (ADR 0018): runs the whole storage stack,
//! `Synced<SafBackend<JniSafIo>>`, against a Kotlin `SafIoBridge` and reports
//! what happened. It exists so the JNI hop, which nothing else exercises, can be
//! tested on a device. It is not the host yet.
//!
//! Kotlin side: `com.vectorzero.nexus.host.NativeHost.selfTest(bridge, cacheDir,
//! stateDir)`, which returns a report string.

use std::path::Path;

use anyhow::{ensure, Context, Result};
use jni::errors::ThrowRuntimeExAndDefault;
use jni::objects::{JObject, JString};
use jni::EnvUnowned;
use nexus_agent::saf_backend::{SafBackend, SafIo};
use nexus_agent::storage::{
    DeleteResult, MkdirResult, RenameResult, Storage, StorageError, VectorClock, WriteResult,
};
use nexus_agent::synced::Synced;

use crate::JniSafIo;

fn clock(device: &str, n: u64) -> VectorClock {
    VectorClock([(device.to_string(), n)].into_iter().collect())
}

/// Runs the checks against any [`SafIo`]. Returns one line per passed check;
/// the first failed check is returned as the error.
pub async fn self_test<I: SafIo + 'static>(
    io: I,
    cache_dir: &Path,
    state_dir: &Path,
) -> Result<Vec<String>> {
    let s = Synced::open(SafBackend::new(io, cache_dir), state_dir).context("opening state")?;
    let mut done = Vec::new();
    macro_rules! check {
        ($name:expr, $cond:expr) => {{
            ensure!($cond, "check failed: {}", $name);
            done.push(format!("ok: {}", $name));
        }};
    }

    let made = s.mkdir_file("/dir", &clock("a", 1), "a").await?;
    check!("mkdir", made.result == MkdirResult::Applied);

    // Larger than one chunk, so ranged reads have to reassemble across calls.
    let data: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
    let wrote = s
        .write_file("dir/a.txt", &data, &clock("a", 1), "a")
        .await?;
    check!("write 200 kB", wrote.result == WriteResult::Applied);
    let part = s.read_file("dir/a.txt", 65_000, 70_000).await?;
    check!("ranged read", part == data[65_000..135_000]);

    let listing = s.list_dir("dir").await?;
    check!(
        "list",
        listing.len() == 1 && listing[0].name == "a.txt" && listing[0].size_bytes == 200_000
    );
    let (_, stored) = s.stat("dir/a.txt").await?.context("stat of a.txt")?;
    check!("stat keeps the clock", stored == clock("a", 1));

    let second = s
        .write_file("dir/a.txt", b"theirs", &clock("b", 1), "b")
        .await?;
    check!(
        "concurrent write conflicts",
        second.result == WriteResult::Conflict
    );
    let copy = second.conflict_path.context("conflict copy path")?;
    check!(
        "conflict copy readable",
        s.read_file(&copy, 0, 100).await? == b"theirs"
    );
    check!(
        "original kept",
        s.read_file("dir/a.txt", 0, 10).await? == data[..10]
    );

    let moved = s
        .rename_file("dir/a.txt", "dir/b.txt", &clock("a", 2), "a")
        .await?;
    check!("rename", moved.result == RenameResult::Renamed);
    check!("old name gone", s.stat("dir/a.txt").await?.is_none());

    // Two devices create the same directory: merged, nothing moved aside.
    s.mkdir_file("/shared", &clock("a", 1), "a").await?;
    s.write_file("shared/x", b"x", &clock("a", 1), "a").await?;
    let merged = s.mkdir_file("/shared", &clock("b", 1), "b").await?;
    check!(
        "concurrent mkdir merges",
        merged.result == MkdirResult::Applied && merged.conflict_path.is_none()
    );
    check!(
        "merge kept contents",
        s.read_file("shared/x", 0, 10).await? == b"x"
    );

    // A directory rename carries the clocks of what is inside.
    s.rename_file("shared", "moved", &clock("a", 3), "a")
        .await?;
    let late = s.write_file("moved/x", b"y", &clock("c", 1), "c").await?;
    check!(
        "rename carries child clocks",
        late.result == WriteResult::Conflict
    );

    let under_file = s
        .write_file("dir/b.txt/child", b"z", &clock("a", 5), "a")
        .await;
    let is_parent_is_file = matches!(
        under_file
            .as_ref()
            .err()
            .and_then(|e| e.downcast_ref::<StorageError>()),
        Some(StorageError::ParentIsFile(_))
    );
    check!("write below a file is refused", is_parent_is_file);

    let escape = s.write_file("../outside", b"z", &clock("a", 6), "a").await;
    check!("path escape refused", escape.is_err());

    let gone = s.delete_file("dir/b.txt", &clock("a", 7), "a").await?;
    check!("delete", gone.result == DeleteResult::Deleted);
    check!("deleted file absent", s.stat("dir/b.txt").await?.is_none());

    Ok(done)
}

/// `NativeHost.selfTest(bridge: SafIoBridge, cacheDir: String, stateDir: String): String`
///
/// Returns "PASS" followed by one line per check, or "FAIL: ..." on the first
/// failure. Never throws; a panic or JNI error is reported as a string too.
#[no_mangle]
pub extern "system" fn Java_com_vectorzero_nexus_host_NativeHost_selfTest<'l>(
    mut env: EnvUnowned<'l>,
    _this: JObject<'l>,
    bridge: JObject<'l>,
    cache_dir: JString<'l>,
    state_dir: JString<'l>,
) -> JString<'l> {
    env.with_env(|env| -> jni::errors::Result<JString<'l>> {
        let report = match run(env, &bridge, &cache_dir, &state_dir) {
            Ok(lines) => format!("PASS\n{}", lines.join("\n")),
            Err(e) => format!("FAIL: {e:#}"),
        };
        env.new_string(report)
    })
    .resolve::<ThrowRuntimeExAndDefault>()
}

fn run(
    env: &mut jni::Env,
    bridge: &JObject,
    cache_dir: &JString,
    state_dir: &JString,
) -> Result<Vec<String>> {
    let cache = cache_dir.try_to_string(env)?;
    let state = state_dir.try_to_string(env)?;
    let io = JniSafIo::new(env, bridge).map_err(|e| anyhow::anyhow!("jni bridge: {e}"))?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    // The blocking pool threads call back into Java; the JVM attaches them on demand.
    rt.block_on(self_test(io, Path::new(&cache), Path::new(&state)))
}

// ── the host itself ────────────────────────────────────────────────────────

use std::sync::{Arc, Mutex};
use std::time::Duration;

use jni::objects::JObject as JObj;
use jni::refs::Global;
use jni::{jni_sig, jni_str, JValue, JavaVM};
use nexus_agent::approval::Approver;
use nexus_agent::host::{serve_storage, ServeOptions};
use nexus_agent::storage_service::StorageService;
use nexus_common::{ClockStore, TombstoneStore};

/// Asks the user through a Kotlin object with `boolean approve(String name, String code)`.
/// The call blocks until the person answers or the Kotlin side times out.
struct JniApprover(Arc<ApproverInner>);

struct ApproverInner {
    vm: JavaVM,
    obj: Global<JObj<'static>>,
}

impl JniApprover {
    fn new(env: &jni::Env, obj: &JObj) -> Result<Self> {
        Ok(Self(Arc::new(ApproverInner {
            vm: env.get_java_vm().map_err(|e| anyhow::anyhow!("jni: {e}"))?,
            obj: env
                .new_global_ref(obj)
                .map_err(|e| anyhow::anyhow!("jni: {e}"))?,
        })))
    }
}

impl ApproverInner {
    fn ask(&self, name: &str, code: &str) -> bool {
        let r = self
            .vm
            .attach_current_thread(|env| -> Result<bool, jni::errors::Error> {
                let n = env.new_string(name)?;
                let c = env.new_string(code)?;
                let out = env.call_method(
                    &self.obj,
                    jni_str!("approve"),
                    jni_sig!("(Ljava/lang/String;Ljava/lang/String;)Z"),
                    &[JValue::Object(&n), JValue::Object(&c)],
                );
                if out.is_err() {
                    // A Kotlin exception must not stay pending on this thread.
                    env.exception_clear();
                }
                out?.z()
            });
        // Anything but an explicit yes is a no.
        r.unwrap_or(false)
    }
}

#[tonic::async_trait]
impl Approver for JniApprover {
    async fn approve(&self, device_name: &str, code: &str) -> bool {
        let inner = self.0.clone();
        let (n, c) = (device_name.to_string(), code.to_string());
        tokio::task::spawn_blocking(move || inner.ask(&n, &c))
            .await
            .unwrap_or(false)
    }
}

struct Running {
    stop: tokio::sync::oneshot::Sender<()>,
    thread: std::thread::JoinHandle<()>,
}

static HOST: Mutex<Option<Running>> = Mutex::new(None);

/// Why the host thread last ended with an error, for `NativeHost.lastError()`.
/// A server that fails after the startup window has nobody to return to.
static LAST_ERROR: Mutex<String> = Mutex::new(String::new());

/// Frames of the screen Kotlin captures (ADR 0019). One per process: the host is
/// started and stopped around it, and the capture service pushes into it.
fn hub() -> Arc<nexus_agent::phone_stream::FrameHub> {
    static HUB: std::sync::OnceLock<Arc<nexus_agent::phone_stream::FrameHub>> =
        std::sync::OnceLock::new();
    HUB.get_or_init(|| Arc::new(nexus_agent::phone_stream::FrameHub::new()))
        .clone()
}

/// The agent logs through `tracing`, which goes nowhere on Android unless
/// something listens. Append it to `host.log` in the config dir, once per process.
fn init_logging(config_dir: &Path) {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = std::fs::create_dir_all(config_dir);
        if let Ok(file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(config_dir.join("host.log"))
        {
            let _ = tracing_subscriber::fmt()
                .with_writer(Mutex::new(file))
                .with_ansi(false)
                .with_max_level(tracing::Level::INFO)
                .try_init();
        }
    });
}

fn record_error(msg: &str) {
    *LAST_ERROR.lock().unwrap() = msg.to_string();
}

/// What `start` hands back to Kotlin.
pub struct Started {
    pub device_id: String,
    pub token: String,
}

/// Starts the host on its own thread and returns once it has had a moment to
/// fail (port taken, bad state dir), so those errors reach the caller.
pub fn start_host(
    io: JniSafIo,
    approver: Arc<dyn Approver>,
    config_dir: &Path,
    cache_dir: &Path,
    display_name: &str,
    port: u16,
) -> Result<Started> {
    let mut slot = HOST.lock().unwrap();
    ensure!(slot.is_none(), "the host is already running");
    record_error("");
    init_logging(config_dir);

    // Where identity, TLS material, peers and clock stores live (ADR 0003).
    // Set before any thread starts reading it.
    std::env::set_var("NEXUS_CONFIG_DIR", config_dir);
    std::fs::create_dir_all(config_dir)?;
    std::fs::create_dir_all(cache_dir)?;
    let cfg = nexus_agent::config::AgentConfig::load_or_create()?;
    let started = Started {
        device_id: cfg.device_id.to_string(),
        token: cfg.auth_token.clone(),
    };
    let clocks = Arc::new(ClockStore::open(config_dir.join("clocks.json"))?);
    let tombstones = Arc::new(TombstoneStore::open(config_dir.join("tombstones.json"))?);

    let backend = SafBackend::new(io, cache_dir);
    let write_lock = Arc::new(tokio::sync::Mutex::new(()));
    // Kept to sweep clocks and tombstones of files that no longer exist (ADR 0011).
    let gc = (
        backend.clone(),
        clocks.clone(),
        tombstones.clone(),
        write_lock.clone(),
    );
    let service = StorageService::new(Synced::new(backend, clocks, tombstones, write_lock));
    let opts = ServeOptions {
        port,
        auth_token: cfg.auth_token,
        device_id: cfg.device_id,
        display_name: display_name.to_string(),
        enable_streaming: false,
        fps: 0,
        quality: String::new(),
        approver,
        phone_stream: Some(hub()),
        shutdown: None,
    };

    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
    let (early_tx, early_rx) = std::sync::mpsc::channel::<String>();
    let thread = std::thread::Builder::new()
        .name("kithmesh-host".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    let _ = early_tx.send(format!("runtime: {e}"));
                    return;
                }
            };
            let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let (backend, clocks, tombstones, write_lock) = gc;
                // A sweep stats every tracked path over the bridge, so it is slow on a big
                // tree: once a day, the same limits as the desktop defaults.
                let sweeper = rt.spawn(nexus_agent::host::gc_loop(
                    backend,
                    clocks,
                    tombstones,
                    write_lock,
                    nexus_agent::host::GcConfig {
                        interval: Duration::from_secs(24 * 3600),
                        tombstone_ttl: Duration::from_secs(24 * 3600),
                        max_entries: 50_000,
                    },
                ));
                let served = rt.block_on(serve_storage(
                    service,
                    ServeOptions {
                        shutdown: Some(stop_rx),
                        ..opts
                    },
                ));
                sweeper.abort();
                served
            }));
            let result = match ran {
                Ok(r) => r,
                Err(p) => {
                    let what = p
                        .downcast_ref::<&str>()
                        .map(|s| s.to_string())
                        .or_else(|| p.downcast_ref::<String>().cloned())
                        .unwrap_or_else(|| "unknown panic".into());
                    Err(anyhow::anyhow!("host panicked: {what}"))
                }
            };
            if let Err(e) = result {
                record_error(&format!("{e:#}"));
                let _ = early_tx.send(format!("{e:#}"));
            }
        })?;

    // A server that is going to fail on startup does so within moments.
    if let Ok(err) = early_rx.recv_timeout(Duration::from_millis(1500)) {
        let _ = thread.join();
        anyhow::bail!("host failed to start: {err}");
    }
    *slot = Some(Running {
        stop: stop_tx,
        thread,
    });
    Ok(started)
}

/// Stops the host and waits for its thread. A no-op if it is not running.
pub fn stop_host() {
    let running = HOST.lock().unwrap().take();
    if let Some(r) = running {
        let _ = r.stop.send(());
        let _ = r.thread.join();
    }
}

/// `NativeHost.start(bridge, approver, configDir, cacheDir, displayName, port): String`
///
/// Returns `"ok <device id> <token>"` or `"error <message>"`.
#[no_mangle]
pub extern "system" fn Java_com_vectorzero_nexus_host_NativeHost_start<'l>(
    mut env: EnvUnowned<'l>,
    _this: JObject<'l>,
    bridge: JObject<'l>,
    approver: JObject<'l>,
    config_dir: JString<'l>,
    cache_dir: JString<'l>,
    display_name: JString<'l>,
    port: jni::sys::jint,
) -> JString<'l> {
    env.with_env(|env| -> jni::errors::Result<JString<'l>> {
        let go = || -> Result<Started> {
            let config = config_dir.try_to_string(env)?;
            let cache = cache_dir.try_to_string(env)?;
            let name = display_name.try_to_string(env)?;
            let io = JniSafIo::new(env, &bridge).map_err(|e| anyhow::anyhow!("jni: {e}"))?;
            let approver: Arc<dyn Approver> = Arc::new(JniApprover::new(env, &approver)?);
            let port = u16::try_from(port).context("port out of range")?;
            start_host(
                io,
                approver,
                Path::new(&config),
                Path::new(&cache),
                &name,
                port,
            )
        };
        let reply = match go() {
            Ok(s) => format!("ok {} {}", s.device_id, s.token),
            Err(e) => format!("error {e:#}"),
        };
        env.new_string(reply)
    })
    .resolve::<ThrowRuntimeExAndDefault>()
}

/// `NativeHost.lastError(): String`, empty if the host never failed.
#[no_mangle]
pub extern "system" fn Java_com_vectorzero_nexus_host_NativeHost_lastError<'l>(
    mut env: EnvUnowned<'l>,
    _this: JObject<'l>,
) -> JString<'l> {
    env.with_env(|env| -> jni::errors::Result<JString<'l>> {
        let msg = LAST_ERROR.lock().unwrap().clone();
        env.new_string(msg)
    })
    .resolve::<ThrowRuntimeExAndDefault>()
}

/// `NativeHost.stop()`: stops the host started by `start`.
#[no_mangle]
pub extern "system" fn Java_com_vectorzero_nexus_host_NativeHost_stop<'l>(
    _env: EnvUnowned<'l>,
    _this: JObject<'l>,
) {
    stop_host();
}

/// `NativeHost.setSharing(on)`: the screen capture started or ended.
#[no_mangle]
pub extern "system" fn Java_com_vectorzero_nexus_host_NativeHost_setSharing<'l>(
    _env: EnvUnowned<'l>,
    _this: JObject<'l>,
    on: jni::sys::jboolean,
) {
    hub().set_sharing(on);
}

/// `NativeHost.pushConfig(config)`: the encoder's SPS/PPS.
#[no_mangle]
pub extern "system" fn Java_com_vectorzero_nexus_host_NativeHost_pushConfig<'l>(
    mut env: EnvUnowned<'l>,
    _this: JObject<'l>,
    config: jni::objects::JByteArray<'l>,
) {
    env.with_env(|env| -> jni::errors::Result<()> {
        hub().push_config(&env.convert_byte_array(&config)?);
        Ok(())
    })
    .resolve::<ThrowRuntimeExAndDefault>();
}

/// `NativeHost.pushFrame(data, keyframe, width, height, timestampMs)`: one encoded frame.
#[no_mangle]
pub extern "system" fn Java_com_vectorzero_nexus_host_NativeHost_pushFrame<'l>(
    mut env: EnvUnowned<'l>,
    _this: JObject<'l>,
    data: jni::objects::JByteArray<'l>,
    keyframe: jni::sys::jboolean,
    width: jni::sys::jint,
    height: jni::sys::jint,
    timestamp_ms: jni::sys::jlong,
) {
    env.with_env(|env| -> jni::errors::Result<()> {
        let bytes = env.convert_byte_array(&data)?;
        hub().push_frame(
            &bytes,
            keyframe,
            width.max(0) as u32,
            height.max(0) as u32,
            timestamp_ms.max(0) as u64,
        );
        Ok(())
    })
    .resolve::<ThrowRuntimeExAndDefault>();
}

/// `NativeHost.setControl(allowed)`: the owner allows (or stops allowing) viewers to control the device.
#[no_mangle]
pub extern "system" fn Java_com_vectorzero_nexus_host_NativeHost_setControl<'l>(
    _env: EnvUnowned<'l>,
    _this: JObject<'l>,
    allowed: jni::sys::jboolean,
) {
    hub().set_control(allowed);
}

/// `NativeHost.nextInput(timeoutMs): LongArray?`: waits for a viewer's input event and returns
/// `[type, keyCode, x, y, button, action, scrollDelta]`, or null on timeout.
#[no_mangle]
pub extern "system" fn Java_com_vectorzero_nexus_host_NativeHost_nextInput<'l>(
    mut env: EnvUnowned<'l>,
    _this: JObject<'l>,
    timeout_ms: jni::sys::jlong,
) -> jni::objects::JLongArray<'l> {
    env.with_env(|env| -> jni::errors::Result<jni::objects::JLongArray<'l>> {
        let wait = Duration::from_millis(timeout_ms.max(0) as u64);
        let Some(ev) = hub().next_input(wait) else {
            return Ok(jni::objects::JLongArray::null());
        };
        let out = jni::objects::JLongArray::new(env, 7)?;
        out.set_region(
            env,
            0,
            &[
                ev.event_type as i64,
                ev.key_code as i64,
                ev.x as i64,
                ev.y as i64,
                ev.button as i64,
                ev.action as i64,
                ev.scroll_delta as i64,
            ],
        )?;
        Ok(out)
    })
    .resolve::<ThrowRuntimeExAndDefault>()
}
