# ADR 0018: Android as a host — Rust core with a narrow Kotlin SAF callback

## Status

Accepted and implemented. Resolves the open question left in the "Update" section of ADR 0017. See the closing update for what shipped and what remains.

## Context

Feature B ("the Dell mounts the phone's storage", issue #59) needs the phone to
serve `FileService`. Since #58, the gRPC server is generic over the `Storage` trait
(`StorageService<S>`), so a phone only has to provide a `Storage` implementation.
Two ways to provide it were left open in ADR 0017:

1. **Kotlin service.** A foreground service implements the gRPC server and the
   storage in Kotlin.
2. **Rust core, Kotlin callback.** The agent runs on the phone as a native library
   (it already cross-compiles: the `android-check` CI job builds `nexus-agent` for
   arm64). Rust serves gRPC; a small Kotlin interface does the SAF I/O.

Facts that decide it:

- **The Android app has no gRPC server.** Its dependencies are `grpc-okhttp`,
  `grpc-android` and the `-lite` protobuf runtime, which are client-side. A Kotlin
  server would need a server transport (`grpc-netty` is heavy and awkward on
  Android; OkHttp has none) or a hand-written HTTP/2 server.
- **Everything else the host needs already exists in Rust:** TLS and optional mTLS
  (ADR 0004/0013), pairing and the token fallback, the trusted-peer store, mDNS
  advertising (ADR 0015), vector clocks and conflict-copy handling
  (ADR 0005–0011, 0016), streaming writes (ADR 0010). Reimplementing them in Kotlin
  means a second copy of the part of Nexus that is easiest to get subtly wrong.
- **The SAF I/O surface is small.** `ContentResolver` and `DocumentsContract` calls
  for list, stat, open-for-read, open-for-write, create, delete, rename.
- **SAF cannot be reached from Rust directly.** It is a Java API, so a bridge is
  unavoidable; the question is only how thin it is.

This reverses the earlier lean towards a Kotlin service, which was made before
checking what the app ships.

## Decision

1. **Rust owns the protocol and all Nexus logic** on the phone: server, TLS, auth,
   discovery, conflict detection, vector clocks, the on-disk clock store.
2. **Kotlin owns only SAF I/O**, behind one interface (working name `SafIo`):
   `list(uri)`, `stat(uri)`, `openRead(uri, offset)`, `openWrite(uri)`, `create`,
   `delete`, `rename`. It holds no Nexus rules and no vector clocks.
3. **The bridge uses file descriptors for bulk data.** Kotlin opens a
   `ParcelFileDescriptor` through `ContentResolver.openFileDescriptor` and passes
   `detachFd()` to Rust, which wraps it as a `std::fs::File`. File contents then
   never cross JNI as byte arrays. Metadata calls (list, stat, create, delete,
   rename) cross JNI as small values.
4. **A new `SafStorage` type implements `Storage`** in `crates/android-browser`
   (Android-only, `cfg(target_os = "android")`) on top of that interface. The
   crate's JNI exports start returning real values instead of `NOT_IMPLEMENTED`.
5. **Vector clocks are kept in a sidecar store in the app's private directory**,
   keyed by document id, because SAF trees have nowhere to put them. The same
   store carries conflict-copy bookkeeping.
6. **A foreground service** (type `dataSync`) hosts the native agent so the OS does
   not kill it, and shows the user what is being shared. Sharing is opt-in per
   directory tree the user picks with `ACTION_OPEN_DOCUMENT_TREE`; the persisted
   URI permission is the scope.
7. **Prerequisite: split the conflict logic out of `FileServiceImpl`.** Review of
   this ADR found that the claim "one implementation of conflict logic" does not
   hold today. `Storage` is a high-level trait whose mutations include conflict
   detection, tombstones and conflict copies, and the only implementation
   (`StorageHost` over `FileServiceImpl` in `host.rs`) has that logic interleaved
   with `tokio::fs` calls. A `SafStorage` written against `Storage` would have to
   reimplement all of it. So before any Android code, introduce a low-level
   backend trait (list, stat, open read/write, create, remove, rename, plus the
   clock and tombstone stores) and move the clock comparison, tombstone and
   conflict-copy rules into a generic layer over it. The local-directory backend
   keeps the existing behaviour; the existing `host.rs` tests must pass unchanged.
8. **Order of work:** (0) the split above; (a) `SafStorage` against a fake `SafIo`, so it is testable on
   the host with `cargo test`; (b) the Kotlin `SafIo` plus an instrumented test on
   the emulator; (c) the foreground service and tree picker; (d) a real-device run
   of the Dell mount against the phone, with results recorded in the README only
   after it works.

## Consequences

- One implementation of conflict logic, shared by laptop and phone hosts. The
  `StorageHost` tests become the conformance suite: `SafStorage` must pass the same
  behavioural cases against a fake.
- The Kotlin surface is small enough to review in one sitting.
- The phone ships a native library, so APK size and the NDK build pipeline become
  part of the app build (Gradle, `cargo ndk`). CI already compiles the Rust side.
- Missing `rename` support in some providers (SAF rename is optional) must surface
  as a typed `StorageError`, not a panic.
- SAF directory listing is slow (one `ContentResolver` query per directory). A
  metadata cache is likely needed; keep it behind `SafStorage`, not in the trait.
- Raw filesystem paths do not exist for SAF documents, so `Storage` paths on the
  phone are document ids mapped from the user-visible relative path. Path-escape
  protection (the `path_escape_is_rejected` case) must hold for that mapping too.
- Not verified yet: that an `fd` obtained through a provider supports `pread` at
  arbitrary offsets for every provider (some return pipes). The design needs a
  fallback: reject ranged reads on non-seekable descriptors with
  `InvalidArgument`, or buffer to a cache file.

## Alternatives considered

- **Kotlin foreground service with its own gRPC server.** Rejected: no server
  transport is shipped in the app, and it duplicates the conflict logic.
- **Pass file contents through JNI as byte arrays.** Rejected: extra copies and
  allocation on large files; the descriptor approach avoids both.
- **Skip SAF and use `MANAGE_EXTERNAL_STORAGE` with real paths.** Rejected: it
  needs a broad permission Play policy restricts, and it bypasses the user's
  choice of what to share. It remains a possible sideload-only mode and would let
  the existing `StorageHost` run unchanged.

## Update: step 0 done

The split exists. `Backend` (`backend.rs`) is the low-level file interface,
`LocalFs` (`local_fs.rs`) is the local-directory backend with the path
confinement, and `Synced<B>` (`synced.rs`) holds the clock, tombstone and
conflict rules for any backend and implements `Storage`. `FileServiceImpl` and
`StorageHost` are gone; the gRPC server runs `StorageService<Synced<LocalFs>>`.
All existing `host.rs` tests pass through that stack. One behaviour change:
whole-file writes now stage to a temp file and rename into place, like streaming
writes always did, instead of writing the destination in place.

## Update: step 1 done

`SafBackend<I: SafIo>` (`saf_backend.rs`) implements `Backend` over a small
path-based `SafIo` interface that the Kotlin side will implement; data moves as
file descriptors. The conformance tests in `synced.rs` now run against both the
local backend and `SafBackend` over a directory-backed fake, and all pass, so the
two resolve conflicts identically. SAF has no atomic replace, so a commit copies
the staged data into the document and a crash mid-copy can leave a partial file.
The JNI export of `SafIo` and the Kotlin implementation are the next steps.

## Update: step 2, Kotlin bridge written and tested on a device

`SafIoBridge` (Kotlin, `android/.../host/`) implements the contract in
`crates/android-browser/src/jni_io.rs`. It is split in two: `SafIoBridge` walks
paths and maps results to the status arrays over a small id-based `DocTree`
interface, and `AndroidDocTree` implements that over `DocumentsContract`.

Tested at two levels:

- 19 JVM unit tests over an in-memory `DocTree`: path walking, every status,
  rename across directories, replace-on-rename, and the exact method names and
  signatures that Rust looks up (renaming one breaks the native side without a
  compile error).
- 7 instrumented tests on a physical tablet, against a real `DocumentsProvider`
  (a directory-backed one in the debug build) through the actual framework,
  including writing and reading back through the detached descriptors.

Found while writing the instrumented tests: tests run in the app's own process,
so the test provider has to be in the debug build of the app, not the test APK
(a different uid is refused as `denied`).

Still not tested: the JNI hop itself (Rust calling this class), and a real
third-party provider (Drive, a USB drive, an SD card), where `move`, `rename` and
descriptor seekability vary. Next: build the native library into the APK and run
the Rust side against this bridge on the device.

## Update: step 2, the JNI hop works on a device

The Rust library is now cross-compiled (`cargo ndk`, arm64) and packaged into
the APK by Gradle (`buildRust` in `app/build.gradle.kts`, which needs cargo-ndk,
an NDK and `protoc`). `NativeHost.selfTest` runs `Synced<SafBackend<JniSafIo>>`
against the Kotlin `SafIoBridge` and a real `DocumentsProvider`.

On a physical tablet (Android 14, arm64) the 17 checks pass: mkdir, a 200 kB
write and ranged read, list and stat, concurrent-write conflict with its copy,
rename, concurrent mkdir merge, directory rename carrying child clocks,
write-below-a-file refused, path escape refused, delete. So the JNI signatures,
descriptor handoff (`detachFd` into a Rust `File`) and status mapping are
verified end to end, not only compile-checked.

Found by the lost-grant test: the Kotlin side sends `denied`, `notfound` and
`unsupported` as bare statuses, and the Rust side turned them into empty error
messages. The Rust side now names the operation and the likely cause.

Still not done: the Android entry point that starts the gRPC server, TLS,
pairing and discovery on the phone; the foreground service and folder picker;
and a real third-party provider (the test provider is directory-backed).

## Update: step 2, the host starts and serves on a device

`NativeHost.start` runs the real host on Android: the Rust gRPC server over
`Synced<SafBackend<JniSafIo>>`, with TLS, mTLS plus token auth, mDNS and beacon
discovery, and the pairing-by-approval listener. To get there `host::run` was
split: `serve_storage` takes any `Storage` and a `ServeOptions` (including the
`Approver` and a shutdown signal), and the desktop `run` keeps the local
directory, the GC loop and the zenity dialog. On Android the person is asked
through a Kotlin `HostApprover`, called from Rust over JNI.

Verified on the tablet (5 instrumented tests, all through the real server and the
app's own gRPC client): TLS and token auth (a wrong token is `UNAUTHENTICATED`),
mkdir and a 150 kB write landing byte for byte on the provider's storage,
list, stat and read, a concurrent write keeping both versions, pairing denied
leaves no trace and pairing approved stores the peer and returns the host's
token, and stop followed by start keeps the same device id.

Found on the way: the TLS crypto provider must be installed before any TLS use;
`run` did it, the new entry point did not, and the server thread panicked with
nothing to show for it. The host now logs to `host.log` in its config dir and
`NativeHost.lastError()` reports a failure after startup.

Still open: a foreground service and folder picker to start it without a test;
the approval prompt as a notification; GC for SAF trees (the loop still walks a
local directory, so it is not started on Android); network behaviour on real
Wi-Fi (the tests connect over loopback); and a laptop mounting the tablet.

## Update: shipped, and what a real network showed

The foreground service, folder picker and Pair / Deny notification are in (#86). A laptop pairs with the tablet by approval (`nexus-mount pair --approval`, #88), mounts it, and can create and remove directories (#87). Clock and tombstone GC runs on the host (#93).

Run over Wi-Fi with no `adb forward`, it found two problems that loopback had hidden:

- **Discovery.** The tablet's mDNS announcement carried only IPv6 link-local addresses, so a client picked an address it could not dial. Clients now also listen for the UDP beacon (port 50054), whose source address always works, and skip link-local addresses (#94).
- **Throughput.** A 20 MB read took 21 s on a link that moves 7 MB/s. Each 64 KB chunk re-walked the SAF path, and the mount made one round trip per 128 KB. The bridge now caches a resolved file for 2 s and the mount reads 1 MiB windows ahead; the same copy takes about 5 s (#96).

Still open: third-party providers (SD card, USB, Drive) are untested; a newly paired device is trusted only after a host restart (#91); the app lists its own host among paired hosts (#92).
