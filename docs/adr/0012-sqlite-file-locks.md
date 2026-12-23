# ADR 0012: several connections per file, through SQLite's own locks

- **Status:** accepted (2026-12-22), in v0.17; Mark approved the `unsafe`
  exception in point 3 (2026-12-23)
- **Context:** hipp assumed one connection owned a database file
  (RISKS.md R4). A second one, hipp or SQLite, was refused in WAL mode and
  not even noticed in rollback mode, where two writers would corrupt the
  file. Issue #67 asks for what SQLite allows: any number of processes on
  one file, readers beside a writer, hipp and SQLite mixed.

## Decision

1. **Take SQLite's locks, at SQLite's bytes.** Rollback mode uses the
   pending, reserved and shared bytes at 1 GiB. WAL mode uses the eight lock
   bytes and the hash tables of the `-shm` file, laid out as `wal.c` does. A
   scheme of our own would be simpler and would not see SQLite, which is the
   whole point.
2. **A new leaf, `locking`, in `xl` only.** It costs about 41 KB, which
   `max` does not have. Without it, nothing changes.
3. **The lock calls are open-file-description locks** (`fcntl` with
   `F_OFD_SETLK` on Linux, Android and macOS) and `LockFileEx` on Windows.
   They belong to one opening of the file, so two connections in one process
   exclude each other with no process-wide table, and closing an unrelated
   descriptor drops nothing. They conflict correctly with the POSIX locks
   SQLite takes. The standard library locks whole files only, so
   `src/oslock.rs` declares these three functions itself. Declaring a foreign
   function needs `unsafe extern`; the functions are declared `safe`, and no
   `unsafe` block exists. That file is the one exception beside `arena`.
4. **The `-shm` file is read and written, not mapped.** Mapping needs
   `unsafe` and shared memory that Rust cannot type. The kernel keeps file
   reads and maps of one file coherent on every supported system. The header
   is written twice and checksummed, as SQLite does, so a torn read is seen
   and retried.
5. **The lock interface is a trait** (`FileLocks`, from `Storage::locks`).
   Storage without locks keeps the one-owner rule. `MemStorage::connect`
   implements it in memory, so tests can check interleavings without files.
6. **Waiting belongs to the storage** (`Storage::busy_wait`), because the
   engine has no clock or runtime. The default does not wait.

```mermaid
sequenceDiagram
    participant R as reader (hipp or SQLite)
    participant F as lock bytes
    participant W as writer (hipp or SQLite)
    R->>F: SHARED
    W->>F: SHARED, then RESERVED
    Note over R,W: both read; the writer fills its journal
    W->>F: PENDING (no new readers)
    W-->>F: EXCLUSIVE refused, busy: wait
    R->>F: unlock
    W->>F: EXCLUSIVE
    W->>W: write pages, delete journal (commit)
    W->>F: unlock
    R->>F: SHARED
    R->>R: change counter moved: drop the cache
```

## How it is checked

- `src/lock.rs` has the specification as a test: every reachable state of
  three connections is enumerated, and none has a reader beside a writer of
  the file, or two writers. It found one error in the first draft.
- `tests/locking_v17.rs` plays the same script with SQLite 3.54.1 in every
  seat, then with hipp in some or all, and compares every answer, error and
  file left behind.
- Five processes (three hipp, two SQLite) move money between accounts at
  once, in three journal modes. Writers are killed at arbitrary moments, and
  every commit they reported must still be there.
- The hipp-only parts of those tests were run by hand as a Windows build
  under Wine. No CI job does that, and no macOS run has been made.

## Consequences

- A new file stays empty until its first commit, as with SQLite, instead of
  getting its page 1 when opened.
- Any statement may now fail with `DatabaseBusy`. A failed `COMMIT` for that
  reason leaves the transaction open, to be tried again.
- Small autocommit writes in WAL mode cost more than with a private log: each
  takes and gives up locks and reads and writes the wal-index through system
  calls, where SQLite reads mapped memory. STATUS.md has the measurements.
  `locking_mode = EXCLUSIVE` avoids it, as in SQLite.
- On network file systems the locks are as good as the file system's, which
  is SQLite's position too.
- A platform with neither call gets a lock that is always refused, so a
  database there answers `DatabaseBusy` rather than running unprotected.

## Alternatives

- **`std::fs::File::lock`:** whole-file, so readers and a writer cannot
  overlap and SQLite does not see it.
- **POSIX `F_SETLK`:** SQLite's choice. It needs a process-wide table of open
  files, because closing any descriptor of a file drops every lock on it.
- **A dependency (`rustix`, `libc`):** the core has none (CLAUDE.md).
