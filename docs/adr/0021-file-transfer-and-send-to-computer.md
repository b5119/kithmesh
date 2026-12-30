# ADR 0021: Moving files between the phone and a computer, and "send to a computer"

Status: Accepted (verified on a tablet; see "Verification")

## Context

Until now files moved only through a mounted folder (FUSE on the computer, the system file picker on the
phone). There was no way to say "put these phone files in that folder on the computer" or the reverse, and
pairing was a separate chore done before anything useful happened.

## Decision

1. **No new protocol.** Transfers use the existing `FileService`: `ListDir`, `MkdirFile`, `WriteFileStream`
   (client-streaming, 256 KiB chunks) and `ReadFile` (server-streaming). A write carries a vector clock
   (the host's clock for that path plus this phone's counter), so overwriting a newer file is refused and
   conflict copies still work (ADR 0007–0009).
2. **The user chooses both ends.** The phone side uses the system picker (files, a folder tree, or a
   destination tree). The computer side uses a folder browser over `ListDir`, with "New folder", and it
   remembers the last folder per computer.
3. **Speed.** One channel per transfer (HTTP/2 multiplexes), three files in flight, flow control through
   `isReady` so a large file is never buffered in memory, and no per-chunk round trips.
4. **Runs in a foreground service** (`dataSync`) so a transfer survives the screen turning off, with a
   notification that shows progress and a Cancel action. A half-written download is deleted.
5. **Send to a computer** is the one-step entry, and the target of Android's Share sheet: pick or share
   files, tap a computer. If it is not paired, the existing approval pairing runs first (ADR 0017): the
   computer shows a code and asks its owner; **nothing is sent until they approve**. Then the folder
   browser opens and the files go. The tablet's own host no longer appears in its list of computers (#92).
6. After pairing from the pairing screen, a sheet asks what to do next (transfer files or view the screen).

## Consequences

- Only the shared folder of the computer is reachable; the host already rejects `..` and absolute escapes.
- No resume yet: an interrupted file restarts. Deliberately left out to keep the first version small.
- A downloaded file that already exists gets a numbered name (Android's `createDocument` behaviour), never
  an overwrite of the user's phone files.

## Verification

- Host: `phone_style_upload_and_download_round_trip` (24 MiB in 256 KiB chunks, byte-for-byte, overwrite,
  stale clock refused) and `empty_file_upload_creates_the_file` in `storage_service.rs`.
- Tablet (IN-101, Android 14): 100 MB sent and fetched byte-for-byte; a nested folder with an empty
  folder both ways; overwrite of an existing file; approval pairing from the send screen (the PC logged the
  request and the owner's approval before any folder was offered). Throughput was ~18 MB/s over an
  `adb reverse` USB link, which is probably the link's limit, not the app's.
- Found and fixed: a flapping Wi-Fi link timed out a call, so files now retry up to 4 times on
  UNAVAILABLE / DEADLINE_EXCEEDED.
- Not verified: speed on a stable Wi-Fi link, the Share sheet entry, cancelling mid-transfer.
