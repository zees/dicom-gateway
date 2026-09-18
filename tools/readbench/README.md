# readbench — where the archive's file-read time actually goes

A standalone, std-only benchmark that reproduces the archive's per-instance read
path and splits it into phases. It exists to answer one question:

> The dashboard's performance tab shows file reads as the largest part of gateway
> time, and loading the same data is 4–5× slower on a corporate Windows box than
> on a bare-metal Linux box at home. Everything is localhost, no SMB, and the
> timing stays constant across repeated runs, so it is not a cold/warm cache
> artefact. Why would *reading* be slow?

## Status: both platforms measured

Windows and Linux are both measured below, and the gap reproduces: **4.9× on the
identical synthetic corpus**, against the 4–5× reported from the field. The
per-open hypothesis is confirmed as the largest single line item but does not
account for all of it — see [the diagnosis](#the-diagnosis-is-per-open--but-not-only-per-open).
What is still missing is a Windows run against a *real* archive directory and
the elevated-shell filter inventory; see [Still open](#still-open).

## Background: what the gateway does per instance

From [`archive::part10::open_instance_payload`](../../src/archive/part10.rs) and
[`backend::payload::FileSlice`](../../src/backend/payload.rs):

1. `File::open(path)`
2. `file.metadata()` for the length
3. one positional read of the whole file — `pread` on unix, `seek_read` on
   windows — for anything under `STREAM_FROM_FILE_MIN` (4 MiB)
4. larger files: a 64 KiB header probe, then `FILE_CHUNK` (1 MiB) reads issued
   on the blocking pool while the instance is being sent

readbench mirrors steps 1–3 exactly, including the same `cfg`-split positional
read, and times each step separately.

## The hypothesis under test

Two candidates explain a platform gap of this size:

- **per-OPEN cost.** On Windows, on-access AV hooks `IRP_MJ_CREATE` — *file
  open*, not write — and scans the whole file before the first read returns. The
  filter-manager stack (AV, EDR, DLP, backup, indexing) is traversed on every
  open. DICOM is one file per instance, so this is paid thousands of times per
  study and never amortised.
- **per-BYTE cost.** Plain throughput: device, filesystem, or read sizing.

The phases are designed to separate them:

| phase | what it isolates |
|---|---|
| P1 | `File::open` alone — where a scan-on-open lands |
| P2 | open + stat |
| P3 | the gateway's exact shape — the number behind the dashboard |
| P4a–d | the same pass, timed per sub-step: open / stat / first 64 KiB / rest |
| P5 | re-read the same bytes from an already-open handle — per-byte cost, no `CreateFile` |
| P6 | one concatenated file read in 1 MiB chunks — throughput with per-file overhead removed |
| P7 | P3 across N threads — does per-file cost parallelise? |

Decision rule, printed by the tool itself:

```
per-open cost dominates  -> P1/P4a large, P5 and P6 fast, P7 scales poorly
per-byte cost dominates  -> P1/P4a small, P5 as slow as P3, P6 near device speed
```

## Windows measurement (2026-09-16)

Windows 11 Enterprise, 600 × 512 KiB synthetic `.dcm` files under `%TEMP%`,
300 MiB total — small enough to sit entirely in page cache, so these are
**floor** numbers with zero physical I/O.

```
phase                        files   wall_ms   mean_us    p50_us    p95_us      MiB/s
P1 open only                   600        42        50        45       104        0.0
P2 open + stat                 600        39        63        49       124     7766.6
P3 gateway read (whole)        600       134       222       215       339     2235.4
P4a   open                     600        35        58        52        96        0.0
P4b   stat                     600         7        11        10        27        0.0
P4c   first 64 KiB             600        14        24        22        51     2588.5
P4d   remaining bytes          600        50        83        81       158     5254.1
P5 re-read, same handle       1800       186        53        48        95     4841.2
P6 one big file, 1 MiB         300        94       312       299       445     3186.3
P7 parallel, 8 threads         600        65       824       789      1387     4644.1

  open is 26% of a gateway read; first read is 11%
  same bytes without an open: 53 us vs 222 us with one (4.2x)
  8 threads gave 2.1x the single-threaded file rate
```

Reading the findings:

- **An open costs as much as reading the whole file.** 58 µs to open; 53 µs to
  read all 512 KiB from an open handle. Open + stat + first read is 42 % of a
  gateway read before the bulk data moves.
- **8 threads returned only 2.1×** — per-open work is serialising below us.
- **Same bytes without an open are 4.2× cheaper**, which is close enough to the
  reported 4–5× to be worth confirming rather than assuming.

Environment, from `Get-MpComputerStatus` / `Get-MpPreference`:

```
RealTime : True
MAPS     : 2      # cloud-delivered protection: reputation lookups on unknown files
ScanOnRT : 0      # RealTimeScanDirection = 0 = scan BOTH incoming and outgoing
```

`RealTimeScanDirection = 0` is Defender's bidirectional setting: **it scans on
read, not just on write.** That alone answers the "why would reading be slow"
puzzle. `MAPSReporting = 2` means an unrecognised `.dcm` can additionally
trigger a cloud reputation lookup.

Not yet captured — both need an elevated shell on the Windows box:

```powershell
fltmc filters                      # what else is stacked on every CreateFile
Get-MpPreference | Select-Object ExclusionPath, ExclusionExtension, ExclusionProcess
```

## Linux measurement (2026-09-18)

Ubuntu, kernel 7.0.0-30-generic, Intel i7-8665U (4 cores / 8 threads, 15 W
mobile part, `powersave` governor), 30 GiB RAM, NVMe, ext4 `rw,relatime`. The
same 600 × 512 KiB synthetic corpus, 300 MiB total, placed on **ext4 — not
`/tmp`**, which is tmpfs on this box and would have measured RAM rather than a
filesystem.

```
phase                        files   wall_ms   mean_us    p50_us    p95_us    p99_us      MiB/s
P1 open only                   600         1         0         1         1         1        0.0
P2 open + stat                 600         1         1         1         2         3   244843.6
P3 gateway read (whole)        600        28        45        44        59        73    10818.5
P4a   open                     600         1         1         1         2         2        0.0
P4b   stat                     600         0         0         0         0         1        0.0
P4c   first 64 KiB             600         2         4         4         5         5    15343.7
P4d   remaining bytes          600        17        27        28        31        45    15674.4
P5 re-read, same handle       1800        49        22        16        36        50    18222.4
P6 one big file, 1 MiB         300        22        73        64       103       120    13552.5
P7 parallel, 8 threads         600        12       147       143       161       369    25792.5

  open is 2% of a gateway read; first read is 9%
  same bytes without an open: 22 us vs 45 us with one (2.0x)
  13552 MiB/s from one file vs 10819 MiB/s file-by-file (1.3x)
  8 threads gave 2.4x the single-threaded file rate
```

Environment, the counterpart to the Defender block above:

```
LSMs : lockdown,capability,landlock,yama,apparmor,ima,evm
AV   : none — no clamav/clamd binaries, no on-access scanner process
```

### Like-for-like: the field gap reproduces

Mean µs on the identical 600 × 512 KiB corpus:

| phase | Windows | Linux (ext4) | Windows / Linux |
|---|---|---|---|
| P4a open | 58 | 1 | **58×** |
| P4b stat | 11 | 0 | — |
| P4c first 64 KiB | 24 | 4 | 6× |
| P4d remaining bytes | 83 | 27 | 3.1× |
| **P3 gateway read** | **222** | **45** | **4.9×** |
| P5 re-read, no open | 53 | 22 | 2.4× |
| P6 throughput | 3186 MiB/s | 13552 MiB/s | 4.3× |

P3's 4.9× is the number to keep: it reproduces the 4–5× reported from the field.
Note that it does so on a box whose CPU is a 2019 15 W mobile part running at
`powersave`. If the corporate Windows machine has the faster silicon, the
measured gap is a lower bound.

### The diagnosis is per-open — but not only per-open

`open()` on ext4 costs **1 µs against 58 µs on Windows**, inside the 1–3 µs this
README predicted. That much is confirmed outright, and it is the largest single
line item: 57 of the 177 µs by which a Windows gateway read exceeds a Linux one
is the open alone.

The rest does not fit a pure per-open story:

- **Per-byte cost is also 2.4–4.3× worse on Windows.** P5 reads the same bytes
  from an already-open handle, with no `CreateFile` and so no scan-on-open —
  53 µs vs 22 µs. P6 moves 3186 MiB/s vs 13552 MiB/s through a single open. The
  confirmation criterion stated in the earlier draft of this README was that P5
  and P6 stay "within ~1.5×"; they do not. Something bills per byte as well,
  whether that is `RealTimeScanDirection = 0` scanning read data, another filter
  in the stack, or plain memory bandwidth on different hardware. This benchmark
  cannot separate those three.
- **Poor P7 scaling turned out to be evidence of nothing.** 8 threads gave 2.1×
  on Windows and **2.4× on Linux with no scanner present at all**. Page-cache
  reads are memory-bandwidth bound, so the decision rule's "P7 scales poorly →
  per-open cost dominates" does not hold. Disregard that line of the rule.

Splitting the 177 µs Windows excess by sub-phase: open + stat ≈ 38 %, moving
bytes ≈ 43 %, remainder buffer zeroing (see Notes). **An AV exclusion should
therefore be expected to recover roughly a third to a half of the gap, not all
of it.**

### Real archive — and the finding that matters more on Linux

Against the live archive (3136 files, 9.3 GiB), using a 250-file / 69 MiB set
small enough to stay in page cache, run twice back-to-back to show steady state:

```
phase                        files   wall_ms   mean_us    p50_us    p95_us    p99_us      MiB/s
P3 gateway read (whole)        250         9        36        31        68        83     7558.6   <- pass 1
P3 gateway read (whole)        250         9        35        31        65        86     7671.6   <- pass 2
P4a   open                     250         1         2         2         3         4        0.0
P5 re-read, same handle        750        14        15        12        36        55    14719.3
P7 parallel, 8 threads         250         4        77        67       146       280    16116.0
```

Real instances behave like the synthetic corpus — open 2 µs, P3 36 µs — and the
two passes agree to within 1 µs.

The same run over **1000 files / 3.5 GiB** looks completely different. That is
still far under the 30 GiB of RAM, but larger than what was actually *free*
beside a running desktop session:

```
P3 gateway read (whole)       1000      5720      5719      1663     19836    125031      617.4
P4a   open                    1000        10         9        10        22        32        0.0
P4c   first 64 KiB            1000       612       612       654       927       982       97.4
```

P3 goes from 36 µs to 5719 µs — **160×** — with a p99 of 125 ms, while `open`
stays at 9 µs. That is not a filter stack, it is the NVMe. The archive is
9.3 GiB, so a sweep across it on a box like this one *is* device-bound, and on
Linux **page-cache residency moves per-instance read cost by two orders of
magnitude more than open cost does.** Linux-side tuning should start there and
not at the open.

It also means the Windows `%TEMP%` numbers and any future real-archive Windows
run are comparable only if both are cache-resident. Size the measured set
against what is *free*, not against total RAM.

### Still open

- Windows against a **real** archive directory rather than `%TEMP%`, which may
  carry different exclusion policy:
  ```powershell
  .\readbench.exe --dir C:\path\to\dicom-archive --limit 250 --threads 8
  ```
  Use `--limit 250`, not 2000: 2000 real instances is ~6.5 GiB here, which stops
  being a page-cache measurement (that is exactly how the 3.5 GiB run above went
  wrong).
- The two elevated-shell commands listed under the Windows section — `fltmc
  filters` and the `Get-MpPreference` exclusion list — are still not captured.
- Whether the per-byte component survives an exclusion. Once the archive
  directory and the gateway process are excluded, re-run: if P5 and P6 remain
  2–4× off the Linux figures, the residue is hardware or a non-AV filter, and
  that part of the gap is not recoverable by policy.

### How the Linux numbers were produced

```bash
cd tools/readbench
cargo build --release

# synthetic, on ext4 — NOT /tmp if /tmp is tmpfs on the box
./target/release/readbench --dir ~/readbench-corpus --generate 600 --size 524288 --threads 8

# real archive: --no-concat, so no multi-GiB _readbench_concat.bin is written
# into a live archive directory
./target/release/readbench --dir ~/app/DICOMGateway/dicom-archive --limit 250 --threads 8 --no-concat
```

## If exclusions turn out not to be obtainable

P6 shows that pulling the same bytes through a single open is meaningfully
faster than file-by-file. Packing a series into one container file would cut the
open count by the series size — a storage-layout change.

The Linux numbers do confirm the per-open diagnosis, so this is now a defensible
option rather than a speculative one, but read the ceiling off the measurements
first: on Windows the open is ~38 % of the platform gap, so container packing
addresses at most that share and leaves the per-byte residue untouched. On Linux
it would buy almost nothing (open is 1–2 µs), where cache residency is worth
160×. Still not the place to start.

## Notes

- Its `Cargo.toml` declares an empty `[workspace]` on purpose, so Cargo does not
  search upward and the gateway's dependency tree — including the egui/eframe
  GUI binaries, which want X11/Wayland development headers — is never resolved.
  `cargo build --release` in this directory needs nothing but a toolchain.
- P6 writes `_readbench_concat.bin` into `--dir` and deletes it afterwards; it
  needs free space equal to the corpus. `--no-concat` skips it, `--keep-concat`
  leaves it behind.
- `--generate` skips any file already present at the right size, so re-running
  it against an existing corpus is cheap.
- The first P3 pass is run and discarded as a warm-up; steady-state cost is the
  question, and the first touch carries the page-cache fill on both platforms.
- **P4a–d do not sum to P3**, and the shortfall is not measurement noise: P3
  allocates its `vec![0u8; len]` *inside* the timed region, so it pays for
  zeroing the whole buffer, while P4c/P4d allocate before starting their timers.
  On Windows that is 222 µs against a P4 sum of 176 µs. P3 remains the right
  number to model the gateway, which allocates per instance too — just do not
  expect the split to reconcile.
- `/tmp` is tmpfs on many Linux boxes, so a corpus generated there measures RAM,
  not a filesystem, and is not comparable to a Windows `%TEMP%` run on disk.
  Measured for contrast on this box, tmpfs was *slower* than ext4 for the same
  corpus (P3 64 µs vs 45 µs) — no readahead, and page faults on first touch.
