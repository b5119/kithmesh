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
