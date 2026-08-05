# Plan 14 — Bounded log files: size rotation and time-based retention

> **Status: implemented.** See "Implementation notes" at the end for where the
> result differs from this plan — most notably the rolled-name floor, without
> which rotation and pruning corrupt each other's ordering.

## Motivation

An instance's log directory grows without bound in two independent ways:

1. **File count.** `init_logging` opens exactly one file per process start,
   named `<YYYYMMDD>_<HHMMSS>_<stem>.log`, via
   `tracing_appender::rolling::never` (src/main.rs:765-783). Nothing deletes
   old files. A service that is restarted daily leaves a file per restart,
   forever.
2. **File size.** The converse case is worse: a service that is *not*
   restarted writes to a single file for months. At `level = "debug"` a busy
   gateway produces tens of MB per day, and the file is only ever closed when
   the process exits.

Today the only mitigation is manual: the tray application's per-instance
`prune >30d` button (src/bin/service_gui/render.rs:339-345 →
`logs::prune(&config, 30)`, src/bin/service_gui/logs.rs:114-131). That helps
case 1 only, and only when an operator is sitting in front of the tray. The
config comment states the situation plainly — "A new file is created per
start; nothing prunes them automatically" (config.toml:53-54).

The gateway also mitigates case 2 only at the *reader* end: the built-in log
viewer reads the last 256 KB precisely because the file may be
"multi-megabyte" (src/bin/service_gui/logs.rs:58-62).

Goal: the log directory is bounded in both time and space, by default, with no
operator action.

---

## Current state — the contracts that must survive

The filename pattern `<YYYYMMDD>_<HHMMSS>_<stem>.log` is load-bearing in three
places, and all three rely on the timestamp prefix sorting lexicographically:

* `instance::latest_log_file` — newest file is the string maximum, chosen
  without any `stat` calls (src/instance.rs:36-57).
* `logs::all_for` — every file of an instance, newest first, filtered by the
  `_<stem>.log` suffix so instances sharing one `logs/` folder stay separate
  (src/bin/service_gui/logs.rs:90-107).
* `logs::prune` — same filter, skips the first (newest) entry because that is
  the file the running service holds open (src/bin/service_gui/logs.rs:114-131).

The proposal below keeps this pattern **unchanged**, which is what lets all
three helpers keep working untouched.

`tracing-appender` cannot do this for us: its `RollingFileAppender` rotates on
time only (`Rotation::{MINUTELY,HOURLY,DAILY,NEVER}`), never on size, and its
`max_log_files` counts rotations rather than applying an age cutoff. Size
rotation means our own `io::Write`.

---

## Design

### 1. Configuration

Three new keys in `[log]`, all with working defaults so existing configs get
bounded logs on upgrade without editing:

```toml
[log]
level = "info"
file = true
#dir = "logs"

# Start a new log file once the current one reaches this size.
# Accepts "10MB", "512KB", "2GB" or a plain byte count. 0 disables size rolling.
max_file_size = "10MB"

# Delete this instance's log files older than this many days. 0 keeps forever.
retain_days = 30

# Hard cap on files kept per instance, applied after `retain_days`.
# Bounds the disk footprint when a busy debug-level instance rolls faster
# than the age cutoff can clear. 0 disables the cap.
max_files = 100
```

Defaults `10 MiB` / `30 days` / `100 files` cap an instance at ~1 GB, with
ample room for the restart-a-day deployment that fills the 30-day window with
30 files. The two limits are deliberately both present: `retain_days` alone
does not bound disk (a debug-level gateway can roll many files a day), and
`max_files` alone does not bound age on an idle instance.

`LogConfig` (src/config.rs:473-506) gains the three fields plus their
`default_*` functions, and the hand-written `Default` impl is extended — the
comment above it already explains why it cannot be derived.

`max_file_size` deserializes from *either* a string with a unit suffix or an
integer, via a small `deserialize_with` helper in `config.rs`
(`KB/MB/GB` = 1024-based, matching how operators read these numbers). No new
dependency: the parser is ~20 lines.

### 2. Rotation: a size-aware writer

New module `src/log_file.rs`, in the library so tests can reach it:

```rust
pub struct RotatingLogFile {
    dir: PathBuf,
    stem: String,          // instance name, e.g. "archive"
    max_size: u64,         // 0 = never roll
    retain_days: u64,
    max_files: usize,
    file: File,
    written: u64,          // bytes in the currently open file
}

impl std::io::Write for RotatingLogFile { … }
```

* `write` rolls **before** writing when `written > 0 && written + buf.len() >
  max_size`, then writes the buffer to the fresh file. Rolling before rather
  than after keeps every file at or under the limit, and the `written > 0`
  guard prevents an infinite roll when a single event exceeds `max_size`.
* Rolling never splits a line: `fmt::Layer` formats a whole event into a
  thread-local buffer and issues exactly one `write` per event, and
  `NonBlocking` forwards each `write` as one message. This assumption is worth
  a comment in the code, since it is the reason no line-buffering is needed.
* `new()` opens the first file in append mode. Append rather than truncate
  matters for the collision case below; for a fresh name it is equivalent.
* The writer is handed to `tracing_appender::non_blocking` exactly as the
  current appender is (src/main.rs:770-772), so all writes happen on the
  single appender thread — no locking, and `written` needs no atomics.

**Rotated file naming.** A rotation simply mints a new name from the current
clock: `<YYYYMMDD>_<HHMMSS>_<stem>.log`, identical in form to a restart. Old
files therefore need no renaming (no `log.1` → `log.2` shuffle), ordering
stays lexicographic, and all three consumers above keep working as written.

If that name already exists — two rotations inside one second, i.e. >1 MB of
log in <1 s, which debug-level bursts can reach — the writer advances the
stamp by one second and retries, looping until a free name is found. Deriving
the collision name by bumping the timestamp rather than adding a `-1` suffix
is deliberate: any suffix inserted before `_<stem>.log` sorts *before* the
unsuffixed name (`-` and `.` are both below `_` in ASCII), which would make
the newest file no longer the string maximum and quietly break
`latest_log_file`.

### 3. Retention: one sweep, two callers

Move the pruning logic out of the tray binary and into the library, next to
the other path knowledge — `src/instance.rs` already exists precisely so "the
tray application has to agree with the running service about where an
instance's log files … are" (src/instance.rs:14-17). That header now also
covers *which* files get deleted.

```rust
// src/instance.rs
pub fn log_files(dir: &Path, stem: &str) -> Vec<PathBuf>;      // newest first
pub fn prune_logs(dir: &Path, stem: &str,
                  retain_days: u64, max_files: usize,
                  keep: Option<&Path>) -> usize;               // → files removed
```

`prune_logs` applies the age cutoff first, then trims the remainder to
`max_files`, and never deletes `keep` (the file currently open) nor the newest
file. `logs::all_for` / `logs::prune` in the tray shrink to thin wrappers, so
the `prune >30d` button keeps working — its hover text
("nothing prunes them automatically") becomes wrong and gets updated.

The gateway calls `prune_logs`:

* once in `init_logging`, right after the first file is opened, and
* inside `RotatingLogFile::roll`, after the new file is in place.

Both points are already off the hot path (a rotation happens once per MB), and
a sweep is a single `read_dir` plus one `metadata` call per file.

**Failure policy: never take the process down for housekeeping.** A failed
rotation keeps writing to the current file; a failed unlink is skipped. There
is no way to log a logging failure, so errors go to stderr once per occurrence
kind, guarded by a flag on the writer to avoid a spam loop.

### 4. What does not change

* The in-memory ring buffer feeding the TUI and `attach`
  (src/main.rs:757-763) — already bounded at 1000 lines.
* The stdout layer and its `info` clamp (src/main.rs:787-799).
* `make_log_path` keeps producing the first filename; the rotating writer
  takes over from there.
* Compression of rotated files (`.log.gz`) is **out of scope**: it would add a
  `flate2` dependency and, more to the point, break the `_<stem>.log` suffix
  filter that all three consumers use.

---

## Implementation steps

1. **config** — three fields on `LogConfig`, `default_*` fns, `Default` impl,
   size-string deserializer + its unit tests. (src/config.rs)
2. **library** — `src/log_file.rs` with `RotatingLogFile`; `log_files` /
   `prune_logs` in `src/instance.rs`; register the module in `src/lib.rs`.
3. **wiring** — `init_logging` builds `RotatingLogFile` instead of
   `rolling::never`, and runs the startup sweep. (src/main.rs:765-783)
4. **tray** — `logs::all_for` / `logs::prune` delegate to `instance::*`;
   update the button hover text. (src/bin/service_gui/logs.rs, render.rs)
5. **docs** — `[log]` table in doc/manual/03_configuration_reference.md:152-157
   (which is also stale: it documents `file` as "string / bool" while the field
   is a plain `bool`), the `[log]` block in config.toml:50-59, the log-file
   discussion in doc/manual/06_operations.md and doc/dcs/06_configuration.md.

## Tests

Unit tests in `src/log_file.rs` and `src/instance.rs`, `tempfile`-backed
(already a dev-dependency):

* writing past `max_size` produces a second file; the first is ≤ `max_size`.
* a single event larger than `max_size` lands whole in one file rather than
  looping.
* a forced same-second rotation yields two distinct names, and the newer one
  is still the maximum under `latest_log_file`'s comparison.
* `prune_logs` removes files older than the cutoff, keeps the newest and the
  `keep` path regardless of age, and honours `max_files`. Ages are set with
  `File::set_modified`, so no `filetime` dependency.
* `max_file_size = 0` and `retain_days = 0` disable their respective limits.
* files belonging to another instance's stem in a shared `logs/` folder are
  never touched.

## Decisions taken

* **`retain_days = 30` ships as the default.** An existing deployment starts
  deleting logs older than 30 days on its next restart; that is intended, and
  belongs in the release notes.
* **`max_file_size` defaults to 10 MB**, not the 1 MB first sketched — at
  `info` level 1 MB is only a few hours of a busy gateway, and the built-in
  viewer opens the newest file only, so smaller files mean more paging for the
  operator. `max_files` was set to 100 to match, keeping the same ~1 GB
  envelope.

---

## Implementation notes

Implemented as planned, with one design addition and two cleanups.

**Rolled names need a monotonic floor** (src/log_file.rs, `mint_path`). The
plan had rotation mint a name from the bare clock and walk forward a second on
collision. That is wrong once pruning is in the picture: after the clock has
been outrun, deleting the oldest file *frees an earlier name*, and the next
roll hands that name to the file being written — which then sorts below files
that were already closed, silently breaking `latest_log_file` and the tray's
"newest first" ordering. The writer therefore carries the open file's stamp
and mints strictly above it, seeded at startup from the newest file the
previous run left behind. `rolling_prunes_surplus_files_without_losing_the_ordering`
is the regression test; it failed against the original design.

**`main::latest_log_file` was dead code** duplicating `instance::latest_log_file`
(same filename contract, no callers) and was removed rather than carried
along. `make_log_path` became `make_log_dir`: naming is now `log_file`'s job,
since it has to mint names on every rotation, not just at startup.

**The docs were wrong about `log.file` before this change** — the manual and
the DCS both described it as a path string (`file = "/var/log/…"`), while the
field has been a plain `bool` for some time. Corrected alongside the new keys
in doc/manual/03_configuration_reference.md, doc/manual/06_operations.md and
doc/dcs/06_configuration.md.

Verified end to end with a scratch instance at `max_file_size = "512B"`:
rotation produced three files, none over the limit, with no line split across
a boundary and `max_files` holding. A second run with backdated files
confirmed startup pruning deletes past `retain_days`, keeps files inside the
window, and leaves another instance's files in the same folder alone.
