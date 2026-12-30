# Kithmesh

> **Formerly Nexus.** The project is now called Kithmesh. Code, crate names,
> the Android package (`com.vectorzero.nexus`), wire identifiers (`nexus.*.v1`)
> and the ADRs still say "Nexus" on purpose: renaming them would break paired
> devices and the installed app, and the ADRs are a historical record. The plan
> for renaming the internals is in [#79](https://github.com/b5119/kithmesh/issues/79).

Personal device mesh: unified file access and remote control across
your own devices, built from scratch in Rust.

This is **not** a generic "virtualize any device" tool — see
[docs/adr/0001-android-fuse-limitation.md](docs/adr/0001-android-fuse-limitation.md)
for why that idea doesn't hold up, and what Kithmesh does instead.
Architecture overview: [ARCHITECTURE.md](ARCHITECTURE.md). Decisions: [docs/adr/](docs/adr/).

## Status at a glance

| Layer | What | State |
|---|---|---|
| 0 | File mesh: host agent + read-write FUSE mount, vector-clock conflict detection | **Working** (Linux↔Linux, and a laptop mounting an Android tablet over Wi-Fi) |
| 0 | Pairing (6-digit code, or approval on an Android host), mDNS + beacon discovery, TLS + token auth | **Working** — LAN-trust only, see [Security](#security-note) |
| 1 | Screen streaming + remote control (Linux host → Android / Linux viewer) | **Core working**; polish items open |
| 2 | Android file access (file picker on the tablet; Android as a host) | **Both built.** The picker is read-only. The Android host shares one chosen folder through a foreground service; a laptop pairs, mounts and edits it over Wi-Fi. Third-party providers (SD card, USB, Drive) untested |
| 3 | Cross-device sync, AI features | Future, nothing started |
| 4 | App-cooperative migration SDK (`nexus-migrate`) | **Crate implemented** (ADR 0012); not yet wired into an app |

CI runs `fmt`, `clippy -D warnings`, build and test on Linux, plus an `android-check` job
(`cargo ndk -t arm64-v8a check -p nexus-agent -p nexus-migrate`) so Android builds cannot
break silently.

## Layer 0: file mesh

Two roles (ADR 0001): a **host** serves a directory over gRPC (`FileService`);
a **client** mounts it via FUSE (Linux/macOS only — Android cannot be a FUSE client).

- [x] Host agent serves a local directory over gRPC (`ListDir`, `Stat`, `ReadFile`, `WriteFile`, `WriteFileStream`, `DeleteFile`, `RenameFile`, `MkdirFile`).
- [x] Read-write FUSE client (`nexus-mount`), whole-file write-back, streaming writes for large files (ADR 0006, 0010).
- [x] **Multi-writer conflict detection** with per-file vector clocks: concurrent edits keep **both** versions (`<name>.conflict-<device>-<ts>`), never silently merged. Covers edit-vs-edit, delete-vs-edit (tombstones), rename/move and directory-level conflicts (ADR 0005–0009, 0016). Clock/tombstone garbage collection (ADR 0011).
- [x] **Data-plane auth + TLS**: shared-secret token over a self-signed cert (ADR 0004).
- [x] **Device pairing**: one-time 6-digit code, 60 s expiry, constant-time compare, per-code attempt cap and per-IP rate limiting (ADR 0013).
- [x] **mDNS discovery** (`_nexus._tcp`): `nexus-agent discover`, `nexus-mount mount --discover` (ADR 0015).
- [x] Android **host** role proven on real hardware: first as the `adb shell` user (TECNO KL4), then as a packaged app through SAF (see Layer 2: feature B).
- [x] **Approval pairing** for an Android host (ADR 0017's follow-up, issue #88): the client prints a 4-digit code, the host shows the same code in a Pair / Deny notification.
- [x] **Discovery on a real network**: a host that mDNS announces without a dialable address is found by its UDP beacon (port 50054).
- [ ] macOS client (macFUSE) build and mount is unverified (issue #9).
- [ ] Concurrent rename-vs-edit semantics (issue #26).
- [ ] TLS-layer rejection of unknown client certs — `custom_tls.rs` exists but is not wired because `tonic` keeps `tls_acceptor()` crate-private (issue #41, #15).

## Layer 1: remote control / screen streaming

Stream the host's screen to a paired tablet/phone and forward touch, keyboard and
mouse input back.

```
┌─────────────┐   gRPC (StreamService)   ┌──────────────┐
│   Tablet      │ <───────────────────── │  Dell/Linux    │
│ Nexus Viewer  │  H.264 video + input   │  nexus-agent   │
│  (viewer)     │ ─────────────────────> │  (host)        │
└─────────────┘                         └──────────────┘
```

**Done**

- [x] **Screen capture**: Wayland via the XDG portal + PipeWire screencast (connects to the portal session's remote, negotiates BGRA/BGRx/RGBA/RGBx); X11 (`XShmGetImage`) fallback.
- [x] **H.264 encode** via `libx264` (ffmpeg-next), tuned for real time: `keyint=15`, no B-frames, in-band SPS/PPS, ~8 Mbps, `ultrafast` + `zerolatency` + `baseline`, `vbv-bufsize=1000`, `vbv-maxrate=8000`, `ref=1`. Intel QSV is used when present; x264-only options are applied only to `libx264` (fixes the QSV preset error).
- [x] **PTS fix**: scaled frames inherit the source PTS and advance by the nominal frame period, ending `non-strictly-monotonic PTS` spam and flicker.
- [x] **Backpressure + metrics**: lock-free capture ring buffer (capacity configurable, drops oldest), bounded 32-frame send channel, and counters logged every 10 s (captured / encoded / sent / dropped-blank / dropped-lag / dropped-channel-full / errors / average capture and encode latency).
- [x] **Input injection** on the host through `uinput` (absolute touch, relative pointer, buttons, scroll, keyboard).
- [x] **Bidirectional gRPC** `StreamService.RemoteControl`: `VideoFrame` out, `InputEvent` in.
- [x] **Android viewer** (Kotlin, MediaCodec, Material 3): mDNS discover, manual IP, 6-digit pairing with TLS trust-on-first-use then certificate pinning; Touch mode and Pointer mode (tap = click, long-press = right click, two-finger scroll); keyboard forwarding as evdev keycodes; auto-rotate and Fit/Fill.
- [x] **Linux viewer** (`nexus-viewer`, winit + pixels). Letterboxes a picture whose shape differs from the window, so a phone's portrait screen is not stretched.
- [x] **Phone screen to laptop** ([ADR 0019](docs/adr/0019-phone-screen-streaming.md)): *Share this device* has a **Show this screen** button. After Android's own consent prompt, the app captures with `MediaProjection`, encodes with `MediaCodec`, and the Rust host serves it as `StreamService` on the same port and auth as the files. Verified on the tablet: the laptop decoded the live screen (820×1280, Baseline H.264) over the paired, authenticated channel; stopping ends the viewer's stream and a viewer that connects while nothing is shared is refused. **View-only**: controlling the phone needs an accessibility service and is a separate decision.
- [x] **Controlling the phone from the laptop** ([ADR 0020](docs/adr/0020-controlling-the-phone-from-the-viewer.md)): off by default and switched on by the phone's owner; an accessibility service performs taps, swipes, scrolling and typing. Verified on the tablet over Wi-Fi. The viewer window follows its size and centres the picture.
- [x] **File transfer and "send to a computer"** ([ADR 0021](docs/adr/0021-file-transfer-and-send-to-computer.md)): send phone files or a whole folder to a folder you choose on the computer, or get files and folders from it into a phone folder you choose, from the app or Android's Share sheet. An unpaired computer asks its owner to approve first. Verified on the tablet: a 100 MB file both ways byte-for-byte (about 18 MB/s over the USB link), nested folders with an empty one, overwrite, and approval pairing from the send screen. Not yet verified: speed over a stable Wi-Fi link, and the Share sheet entry.
- [x] End-to-end tested: tablet (IN-101, Android 14) ↔ Dell (Wayland/GNOME), 1920×1080 @ 30 fps stable.

**Open**

- [x] **Android Documents Provider** (Layer 2, feature A): `NexusDocumentsProvider` is a pure Kotlin `DocumentsProvider` that displays every paired Nexus host as a root in the system file picker. `queryChildDocuments` → ListDir, `queryDocument` → Stat (backed by `MetaCache`), `openDocument` → ranged ReadFile via `StorageManager.openProxyFileDescriptor` with `ReadAheadBuffer` for sequential reads. Read-only for now; write modes deferred. Verified on emulator; 18 unit tests pass. See `android/app/src/main/java/com/vectorzero/nexus/documents/`.

- [ ] Always-on host: systemd user service/autostart; portal grant persistence (GNOME re-prompts each session).
 - [ ] Tablet auto-connect to the last-paired host (the earlier attempt was removed from `PairingActivity` in `927fb9b`).
 - [ ] Adaptive bitrate; VAAPI detection and fallback.
 - [ ] Clipboard sync (text, image).
 - [ ] Multiple monitors.
 - [ ] ADR 0014 still describes X11 capture and QSV as the primary path; the code now prefers PipeWire on Wayland. ADR needs an update.

## Layer 2: Android file access — built (feature A)

[ADR 0017](docs/adr/0017-layer-2-android-file-access.md) describes the Android Documents Provider approach. A pure Kotlin `NexusDocumentsProvider` (lines 38–196 of `android/app/src/main/java/com/vectorzero/nexus/documents/NexusDocumentsProvider.kt`) displays every paired Nexus host as a root in the system file picker. Calls match the Android SAF callbacks:

| Android callback | Nexus RPC |
|------------------|-----------|
| `queryRoots` | one root per host in `[HostStore]` |
| `queryChildDocuments` | `ListDir` via `FileClients.forHost(host).list(parent.path)` |
| `queryDocument` | `Stat` (usually served from `[MetaCache]`) |
| `openDocument` (read) | ReadFile ranges, via a proxy file descriptor backed by `[ReadAheadBuffer]` |

Document ids are `<hostId>:<path>` (`[DocId]`). Reads use `StorageManager.openProxyFileDescriptor`, which gives callers real random access (seeking in a video does not download the whole file), backed by a `[ReadAheadBuffer]` so sequential reads cost one RPC per 256 KiB. Reads are read-only; write modes are refused for now (deferred to a later ADR).

- **Built and verified**: emulator + 18 unit tests (`DocIdTest`, `MetaCacheTest`, `ReadAheadBufferTest`).
- **Read-only for now**: write modes deferred to a later ADR.
- **LAN-trust only**: same as the rest of Nexus — not hardened for hostile networks.

## Layer 2: Android file access — feature B (Android as a host)

Feature B: "the laptop mounts the phone's storage". [ADR 0018](docs/adr/0018-android-host-architecture.md) records the design: the gRPC server, TLS, auth, discovery and conflict logic stay in Rust (`crates/android-browser`, loaded over JNI), and Kotlin does only the Storage Access Framework calls (`SafIoBridge`).

**Progress: built and verified on a real tablet (IN-101, Android 14) over Wi-Fi.**

- **Layers.** `Backend` (`LocalFs` on a desktop, `SafBackend` on Android) → `Synced` (conflict rules, shared by both) → `StorageService` (gRPC).
- **App.** *Share this device* in the app: pick a folder (a persistent SAF grant), start a foreground service, approve each new device from a Pair / Deny notification. Nothing outside the chosen folder is shared.
- **Verified by hand, no `adb forward`:** pair by approval, find the tablet by beacon, mount, byte-identical 20 MB transfers both ways, directory create/move/remove, an edit made on the tablet appearing on the laptop. 14 instrumented tests run on the device.
- **Maintenance.** Clock and tombstone GC runs on the Android host (ADR 0011).
- **Throughput.** A 20 MB download takes about 5 s over Wi-Fi (about 4 MB/s on a link that does 7 MB/s).

**Not done:** providers other than the primary storage volume (SD card, USB, Drive; step 4 of the plan), live trust of a newly paired device without a host restart (#91), the app listing its own host as a paired host (#92), and streaming the *phone's* screen to the laptop (not started; ADR 0014 covers only the other direction).

**Done in the Phase 0 cleanup**

- [x] `nexus-agent` builds for Android again: `nexus-stream` (PipeWire/ffmpeg) is a non-Android dependency, and `serve --enable-streaming` errors cleanly on Android.
- [x] CI `android-check` job guards the Android build.
- [x] The never-compiled Rust SAF scaffolding (`saf_bridge.rs`, `crates/android-browser`) was removed.
- [x] `nexus-migrate` Android build fixed (`jni::Outcome` import).

**Still to do**

- [x] Kotlin `NexusDocumentsProvider`, read-only (`ListDir`, `Stat`, `ReadFile`)
- [ ] Writes and conflict handling from the picker
- [x] `Storage` trait with a local-filesystem implementation
- [x] Android host implementation (feature B)

## Workspace layout

```
crates/
├── common/          shared types: DeviceId, FileEntry, VectorClock, ClockStore, TombstoneStore, errors
├── proto/           gRPC schemas: file / pair / stream / migrate services + generated code
├── agent/           nexus-agent — HOST daemon: FileService, pairing, mDNS, GC, streaming host
├── fs/              nexus-mount — CLIENT: FUSE mount + pairing (Linux/macOS)
├── stream/          screen capture, H.264 encode/decode, uinput injection, nexus-viewer
└── migrate/         nexus-migrate — app-cooperative state migration SDK (+ Kotlin binding)
android/             Kotlin viewer app (minSdk 26, compileSdk 35)
docs/adr/            ADRs 0001–0018
```

## Quickstart (Linux)

```bash
# Prerequisites (Debian/Ubuntu); see CONTRIBUTING.md for other platforms.
# Streaming also needs ffmpeg dev libs, libx264, libpipewire-0.3-dev (CI installs the full list).
sudo apt install -y protobuf-compiler libfuse3-dev pkg-config

cargo build --workspace          # capped to 2 jobs by .cargo/config.toml
```

**1. Pair the devices (once).** On the host, start the pairing listener (port 50052);
it prints a one-time 6-digit code that expires in 60 s:

```bash
./target/debug/nexus-agent pair-mode --display-name "dell"
# on the client:
./target/debug/nexus-mount pair --host 192.168.1.50 --code 123456
```

An Android host (the app's **Share this device** screen) pairs by approval instead. The
client prints a 4-digit code, the tablet shows the same code in a Pair / Deny notification,
and you tap Pair after checking they match:

```bash
./target/debug/nexus-mount pair --host 192.168.1.60 --approval --display-name "laptop"
```

A host that already enforces mutual TLS trusts a newly paired device's certificate only after it restarts (issue #91); until then the paired client falls back to the host's token, which pairing hands over.

**2. Serve and mount.** First run generates `agent.json` (device id + auth token) and
`cert.pem`/`key.pem` under `~/.config/nexus/` (or `$NEXUS_CONFIG_DIR`).

```bash
# Host
./target/debug/nexus-agent serve --serve-dir ~/nexus-test-share --port 50051
# add --enable-streaming to also stream the screen

# Client (paired device, found via mDNS)
mkdir -p ~/nexus-mount
./target/debug/nexus-mount mount --discover --mountpoint ~/nexus-mount
# or by address, with the token and cert from the host:
TOKEN=$(python3 -c "import json;print(json.load(open('$HOME/.config/nexus/agent.json'))['auth_token'])")
./target/debug/nexus-mount mount --remote https://127.0.0.1:50051 --mountpoint ~/nexus-mount \
    --token "$TOKEN" --ca-cert "$HOME/.config/nexus/cert.pem"

ls ~/nexus-mount && echo "edited from the Dell" > ~/nexus-mount/some-file.txt   # writes through
fusermount3 -u ~/nexus-mount
```

**3. Stream the screen** (Linux viewer shown; the Android app does the same). To see an Android host's screen, start *Share this device*, tap **Show this screen**, then `nexus-viewer --host <tablet address>:50051 --trusted --host-id <its device id>`.

```bash
./target/debug/nexus-agent serve --enable-streaming --fps 30
./target/debug/nexus-viewer --discover --trusted
```

Other agent commands: `nexus-agent list-peers`, `nexus-agent discover`.

Writes carry a vector clock; if two devices edit the same file independently the
host keeps both. See [ADR 0005](docs/adr/0005-vector-clock-conflict-detection.md)
and [ADR 0006](docs/adr/0006-fuse-read-write-mount.md).

## Android

- **Viewer app** (`android/`): works today for Layer 1; build with Android Studio or `./gradlew assembleDebug`.
- **Android as a host**: the same app has a *Share this device* screen (foreground service plus folder picker). It runs the Rust host in-process over JNI; see Layer 2 above and [ADR 0018](docs/adr/0018-android-host-architecture.md). Build with `./gradlew installDebug` (the Gradle build compiles the Rust library with `cargo-ndk`).

## Security note

The data plane is **authenticated and encrypted** (token over self-signed TLS, ADR 0004),
and devices now join through a **one-time code with attempt limits and IP rate limiting**
(ADR 0013). It is still **LAN-trust only**:

- one flat shared secret per agent, stored in plaintext in the agent's config
- no per-device revocation or key rotation
- unknown client certificates are rejected at the gRPC layer, not the TLS layer (issue #41)
- the Android viewer presents no client certificate; it authenticates by token only

Fine for your own LAN, not hardened for hostile networks.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md). Before a PR:
`cargo fmt --all && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace`.
