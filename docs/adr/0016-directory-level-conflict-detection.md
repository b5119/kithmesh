# ADR 0016: Directory-Level Conflict Detection

## Status

Accepted

## Context

ADR 0005 introduced per-file-path vector clock conflict detection. ADR 0006 extended this to FUSE read/write mounts. ADR 0008 covered delete-vs-edit, and ADR 0009 covered rename/move. In all of these, the unit of conflict detection is the **individual file path**. Directory operations (creating a directory, deleting a directory while files exist inside it) are not modeled in the clock system.

Two concrete scenarios are unhandled:

1. **Concurrent mkdir at the same path**: Device A creates `/shared/foo/` and Device B creates `/shared/foo/` independently. Both succeed locally, but on sync the second write overwrites the first directory's clock entry with no conflict signal.

2. **Write-into-deleted-directory**: Device A deletes `/shared/work/` (which creates a tombstone for that path). Device B writes `/shared/work/report.txt`. Under the current file-level clock model, the write succeeds because the clock for `/shared/work/report.txt` is independent of the tombstone for `/shared/work/` — the system has no mechanism to detect that a parent was deleted.

This ADR addresses both scenarios with minimal changes to the existing vector clock infrastructure.

### Scope

| In scope | Out of scope |
|---|---|
| Concurrent mkdir at the same path → merge (§2, revised) | Changes to the FUSE layer (ADR 0006) |
| Write-into-deleted-directory → recreate the directory | Per-directory rename history (§5) |
| Concurrent deep trees and directory rename (§5) | |
| ADR documenting the policy | |

## Design Decisions

### 1. Directories Are Minimally Clock-Tracked for Conflict Detection

**Decision:** Directories are tracked in the vector clock store ONLY when created via the `MkdirFile` RPC. The clock entry for a directory records which device created it, enabling concurrent-mkdir detection. Directory clock entries are lightweight (a single clock entry per created directory) and do not participate in per-file conflict resolution.

Rationale: Without a clock entry, two devices creating the same directory independently cannot be detected as a conflict. The minimal tracking is limited to the mkdir path only — directory deletion does not produce a tombstone (see §4), and writes into a directory do not consult the directory's clock entry.

### 2. Concurrent mkdir → Merge

**Decision (revised):** Two devices creating the same directory independently via `MkdirFile` are merged into one directory. When the second `MkdirFile` arrives and the path already exists as a directory with a clock that is concurrent with the incoming one, the handler keeps the directory where it is, stores the merge of the two clocks, and answers `Applied` with no conflict path. Nothing is renamed.

This replaces the first version of this ADR, which renamed the existing directory to `<path>.conflict-<device_id_short>-<timestamp>` and created a fresh one. That was wrong for two reasons. A directory has no content of its own, so there is nothing to keep apart: both devices wanted the same empty container. And the move took everything inside the directory with it. Two devices that built `/a/b/c/d` and `/a/b/c/e` concurrently each create every ancestor, so every shared ancestor looked like a conflict and the two trees were split into `/a/b/c` and `/a/b/c.conflict-…`, with the files of one branch moved away from the path its owner uses.

The conflict rename is still used where there is real content in dispute: a *file* in the way of a `MkdirFile` is moved aside (the second half of the old rule), and two files at the same path conflict as in ADR 0005.

A separate case is a `write_file`, `write_file_stream` or `mkdir_file` whose parent path is a file, not a directory.

**Decision:** Refuse it with a typed error (`StorageError::ParentIsFile`, gRPC `FAILED_PRECONDITION`) and change nothing. The file in the way is not moved aside, because unlike the same-path cases above there is no concurrent version of the *same* path to preserve, and renaming a file that a user did not touch would be a surprise. The client can resolve it (rename or delete the file) and retry. Both backends behave this way (tests run against each).

### 3. Write-into-Deleted-Directory → Recreate

**Decision:** When a write targets a path whose parent directory has been tombstoned, the handler recreates the directory before writing the file. The file write proceeds normally; the parent directory's tombstone is not removed (it remains as a record of the deletion).

This follows the same "edit wins" semantics as delete-vs-edit on files (ADR 0008): if one device deletes a directory and another writes into it, the write succeeds and the directory is implicitly resurrected.

### 4. Deletion of Non-Empty Directory

**Decision (revised):** A directory is deleted only when it is empty. Deleting one that still holds entries fails with `StorageError::NotEmpty`, which is gRPC `FAILED_PRECONDITION` with a message starting "directory not empty", and the FUSE mount maps to `ENOTEMPTY`. A client removes a tree from the bottom up, as `rm -r` does.

*Original decision (superseded):* deleting a non-empty directory succeeded and orphaned the files for GC to clean up. That could silently lose data on the host and could not be the same on a SAF backend, so the rule was tightened with `rmdir` support on the mount (#87).

### 5. Concurrent Trees and Directory Rename

**Concurrent deep trees.** Follows from §2. Devices that concurrently create `/a/b/c/d` and `/a/b/c/e` end up with one tree holding both branches, and the clock of each shared ancestor records both creators. Covered by `concurrent_trees_below_one_parent_merge`, which runs against both backends.

**Directory rename.** Renaming a directory moves the directory on disk, and the clock entries and tombstones for everything below it move to the new path in the same step (`rekey_subtree`). Before, they stayed behind under the old path, so a later write to a moved file found no clock, was treated as a first write, and silently replaced a concurrent edit. Now it conflicts as it would have before the move. A directory cannot be renamed into itself (`InvalidArgument`, nothing changes).

What a directory rename does not do: a concurrent write to a file *inside* the old path, arriving after the rename, finds its parent missing and recreates it (§3). The rename is not undone and the data is not lost, but the file ends up in the old directory's recreated, otherwise empty, parent. Resolving that into the renamed directory would need rename history per directory, and is left open.

### 6. Known Gaps

- A concurrent write below a directory that was renamed away (see above).
- Two devices renaming the same directory to different names. The second rename finds the old path missing and returns `NotFound`; the first device's name wins and the second client has to look again.

## References

- ADR 0005: Vector Clock Conflict Detection
- ADR 0006: FUSE Read/Write Mount
- ADR 0008: Delete-vs-Edit Conflicts
- ADR 0009: Rename/Move Support
- ADR 0011: Clock/Tombstone GC
