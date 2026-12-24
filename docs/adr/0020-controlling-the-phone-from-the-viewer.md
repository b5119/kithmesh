# ADR 0020: Controlling the phone from the viewer

## Status

Accepted. Follows ADR 0019, which streams the phone's screen view-only, and ADR 0014, which deferred "Android as a host" control to an `AccessibilityService`.

## Context

`StreamService.RemoteControl` already carries `InputEvent`s from the viewer. The Linux host injects them with `uinput`. Android has no equivalent for ordinary apps: the only supported way for an app to tap, swipe and type in *other* apps is an `AccessibilityService`, which the user must enable by hand in system settings. That is a deliberate barrier and this design keeps it.

Problems found in the viewer while reading it for this:
- mouse button events carry `x = y = 0`, and moves carry window pixels, not picture pixels (so letterboxing and scaling break them);
- `key_code` is winit's internal enum value, not the Linux keycode the protocol specifies;
- the scroll wheel is not forwarded;
- input is read only when a video frame arrives, so on a still screen it waits for the next repeated frame.

## Decision

1. **Control is off until the owner turns it on, twice.** The accessibility service must be enabled in Android settings (Android's rule), and the app has its own "Allow viewers to control this device" switch, default off, reset to off each time the host starts. The Rust hub drops viewer input unless that switch is on, so a viewer cannot control a phone whose owner only meant to share the picture.
2. **Same channel, same auth.** Input arrives on the existing `RemoteControl` stream from an already authenticated, paired viewer. No new port or credential.
3. **The hub queues events; Kotlin pulls them.** `FrameHub` keeps a bounded queue (oldest dropped) and `NativeHost.nextInput(timeoutMs)` blocks on it. A Kotlin thread started with the screen share feeds the accessibility service.
4. **Events are in encoded-frame pixels**, the same space as `VideoFrame.width/height`. The phone scales them to real screen pixels. The viewer maps window position through the letterbox to picture pixels; it also tells the host nothing else, because the phone already knows its own size.
5. **Gestures.** Pointer press, moves and release become one gesture: a tap, a long press (held 500 ms or more without moving), or a swipe along the recorded path with the recorded timing. A scroll-wheel notch becomes a short vertical swipe at the pointer. Right click is Back. This is not live dragging; the finger path is replayed on release, which is the limit of `dispatchGesture`.
6. **Keys.** Esc is Back, Home is Home, End is Recents. Printable keys, Backspace and Enter edit the focused text field (`ACTION_SET_TEXT`), with Shift and a US layout. Keys with no meaning on a phone are ignored.
7. **Visible while on.** The share notification says the device can be controlled when the switch is on.

## Consequences

- With the switch off, a viewer sees the screen and nothing it sends does anything.
- Typing works only in a focused text field the accessibility service can read. Some apps (banking, password fields) hide their content from accessibility; control there is limited by Android, and not worked around.
- Drags replay after release, so dragging an item shows no live motion. Live drag would need continuing strokes, a later refinement.
- The viewer's fixes also correct input for the Linux host.

## Alternatives considered

- **`adb`/shell input injection.** Not available to an app on its own.
- **Root or `INJECT_EVENTS`.** Not available to a normal app.
- **Enabling the service for the user.** Android does not allow it, and it should not.
- **One switch only (the accessibility setting).** Rejected: that setting is global and persistent, but sharing a screen is a per-session decision, so the per-session switch is the one that governs control.
