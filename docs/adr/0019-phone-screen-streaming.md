# ADR 0019: Streaming the phone's screen to a laptop

## Status

Accepted. Builds on ADR 0014 (which deferred "Android as stream host") and ADR 0018 (the Android host).

## Context

ADR 0014 made streaming symmetrical in principle: a host captures and encodes, a viewer decodes and sends input. Only one half was built: a Linux host streams to a Linux or Android viewer. The tablet can already share files with a laptop (ADR 0018). The missing direction is seeing the phone's screen on the laptop.

Facts that shape the design:

- `StreamService.RemoteControl` already carries H.264 `VideoFrame`s one way and `InputEvent`s the other. Nothing in the protocol is Linux-specific, and `nexus-viewer` already decodes and displays it.
- The Android host runs the gRPC server in Rust (`serve_storage`, in-process over JNI), with TLS, mTLS, token auth and approval pairing. A second service on the same port gets all of that for free.
- Android has no PipeWire or ffmpeg, but it has `MediaProjection` for capture and `MediaCodec` for hardware H.264 encode, which hands out Annex-B NAL units, the format the existing viewer decodes.
- Android 14 requires a foreground service of type `mediaProjection`, started after the user accepts the system "start recording" prompt, and each capture session needs that consent.

## Decision

1. **Capture and encode in Kotlin, serve in Rust.** A `ScreenShareService` (foreground, type `mediaProjection`) creates a `VirtualDisplay` that renders into a `MediaCodec` encoder's input surface. Every encoded buffer is pushed into the Rust host over JNI (`NativeHost.pushFrame`).
2. **A frame hub in `nexus-agent`** (`phone_stream.rs`, no ffmpeg, compiled and tested on every target). It keeps the codec config (SPS/PPS) and the frames since the last keyframe, and fans frames out to viewers over a bounded broadcast channel. A new viewer is sent the config plus that group of pictures, then live frames, so it starts on a keyframe without asking the phone for one. A viewer that falls behind skips to the next keyframe, never decoding a broken delta (the same rule the Linux host applies).
3. **One more service on the existing server.** `ServeOptions` gains an optional hub; when present, `StreamService` is added to the same router behind the same interceptor. Nothing new is exposed and nothing new needs pairing.
4. **View-only first.** The hub's `RemoteControl` ignores `InputEvent`s. Controlling the phone needs an `AccessibilityService` the user enables by hand in system settings; that is a separate decision and a separate ADR.
5. **Consent is per session and visible.** Sharing starts only from a button in the app, after Android's own prompt, with a persistent notification and a Stop action. The app never starts capture on a viewer's request. A viewer connecting while no capture is running gets `FAILED_PRECONDITION` ("the phone is not sharing its screen").
6. **Viewer.** `nexus-viewer` gains the host's stored token (from `trusted-certs.json`, as the file mount does) and handles a changing frame size, since a phone rotates.

## Consequences

- The laptop sees the phone's screen over the same pairing and trust as the files. No new port, no new credential.
- Latency and quality depend on the encoder settings: start at the screen's size capped at 1080 on the long edge, 30 fps, about 4 Mbit/s, a keyframe every 2 s; tune on the device.
- A keyframe is only available every 2 s, so a viewer that joins waits up to the cached group of pictures, not for a new keyframe; memory is bounded by the cache cap.
- No audio (as ADR 0014). Secure content (some banking apps, DRM video) is blanked by Android in the capture; that is the OS's rule and is not worked around.
- Revoking the screen share is one tap (Stop) or the system's own indicator.

## Alternatives considered

- **Encode in Rust on Android (ffmpeg or x264 via NDK).** Rejected: no hardware encoder, a large native dependency and a battery cost, for no gain over `MediaCodec`.
- **A separate Kotlin gRPC server for the stream.** Rejected: a second port, second auth and second pairing for the same device.
- **Ask the phone for a keyframe whenever a viewer joins.** Rejected for now: needs a JNI call back into Kotlin and a wait; caching one group of pictures is simpler and starts at once.
- **Include remote control in this step.** Rejected: it needs a different permission model and is the riskier half.
