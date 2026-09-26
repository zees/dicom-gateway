# readbench — where the archive's file-read time actually goes

A standalone, std-only benchmark that reproduces the archive's per-instance read
path and splits it into phases. It exists to answer one question:

> The dashboard's performance tab shows file reads as the largest part of gateway
> time, and loading the same data is 4–5× slower on a corporate Windows box than
> on a bare-metal Linux box at home. Everything is localhost, no SMB, and the
> timing stays constant across repeated runs, so it is not a cold/warm cache
> artefact. Why would *reading* be slow?

## Status

Measured so far: Windows twice (09-16, and an A/B of two AV-policy locations on
09-18), and Linux twice (09-18, the second run with P8/P9). Three allocator
controls (P8b, P3r, P7r) were added after that and **have run on Linux only**.
The next step is a Windows run of them. See [Still open](#still-open).

Where it stands — detail in [What the numbers say](#what-the-numbers-say):

- **Opening a file is ~30× slower on Windows** (29 µs vs 1 µs). This is the only
  cost a different AV path policy moved, and it moved it by a quarter.
- **Reading bytes out of the page cache runs at 38 % of the Windows box's own
  memory speed, against 81–93 % on Linux.** Single-threaded memcpy is the same
  speed on both boxes (~15 000 MiB/s), so this is the Windows read path, not
  hardware.
- **Concurrent reads don't scale on Windows.** 8 threads read files at ~1× the
  single-thread rate, using 21 % of the bandwidth those same 8 threads get from a
  plain memcpy. This is the largest multiplier measured. Whether the threads
  wait on the file path or on **allocating their buffers** is not yet known —
  P7r answers it.
- **Neither of the last two changed between the two AV-policy locations.**
- **The platform gap depends on the Windows machine's state.** Single-threaded,
  it measured 4.9× on 09-16 and 2.4× on 09-18. With 8 concurrent readers it is
  5.4× per file.

## Background: what the gateway does per instance

From [`archive::part10::open_instance_payload`](../../src/archive/part10.rs) and
[`backend::payload::FileSlice`](../../src/backend/payload.rs):

1. `File::open(path)`
2. `file.metadata()` for the length
3. one positional read of the whole file — `pread` on unix, `seek_read` on
   windows — into a freshly allocated `vec![0u8; len]`, for anything under
   `STREAM_FROM_FILE_MIN` (4 MiB)
4. larger files: a 64 KiB header probe, then `FILE_CHUNK` (1 MiB) reads issued
   on the blocking pool while the instance is being sent

Within one retrieve these run **sequentially**: a single detached blocking task
walks the instance list and hands payloads to a channel of depth 4
([`backend/archive.rs`](../../src/backend/archive.rs), the `spawn_detached` loop).
Concurrency arises only *across* operations, from several associations or
parallel WADO requests. So P3 models one retrieve, and P7 models several running
at once.

readbench mirrors steps 1–3 exactly, including the same `cfg`-split positional
read, and times each step separately.

## The hypothesis under test

Two candidates were proposed at the start:

- **per-OPEN cost.** On Windows, on-access AV hooks `IRP_MJ_CREATE` — *file
  open*, not write — and scans the whole file before the first read returns. The
  filter-manager stack (AV, EDR, DLP, backup, indexing) is traversed on every
  open. DICOM is one file per instance, so this is paid thousands of times per
  study and never amortised.
- **per-BYTE cost.** Plain throughput: device, filesystem, or read sizing.

The measurements added two more that neither hypothesis covered: serialisation
of concurrent reads, and the allocator.

| phase | what it isolates |
|---|---|
| P1 | `File::open` alone — where a scan-on-open lands |
| P2 | open + stat |
| P3 | the gateway's exact shape — the number behind the dashboard |
| P4a–d | the same pass, timed per sub-step: open / stat / first 64 KiB / rest |
| P5 | re-read the same bytes from an already-open handle — see Notes for why this is *not* a clean per-byte number |
| P6 | one concatenated file read in 1 MiB chunks — throughput with per-file overhead removed |
| P7 | P3 across N threads — does per-file cost parallelise? |
| P8 | allocate a file-sized buffer, touch every page, free it — **no I/O**; the allocator and page-fault share of P3 |
| P9 | memcpy the corpus's volume in 1 MiB chunks — **no I/O**; the memory-speed ceiling P6 should approach |
| P9b | P9 across N threads — the ceiling P7 should approach (not a reliable one; see Notes) |
| P8b | P8 across N threads — **no I/O**; does allocating in parallel scale at all? |
| P3r | P3 into one buffer allocated before the timers — what buffer reuse saves |
| P7r | P7 with one reused buffer per thread — its scaling over P3r, against P7's over P3, separates allocator waits from file-path waits |

P8b, P3r and P7r run last, after P9b, so every earlier phase stays comparable
with runs made before they existed.

Decision rule, printed by the tool itself:

```
per-open cost    -> P1/P4a large next to P4c/P4d
per-byte cost    -> P6 well below P9: the read path, not memory, limits throughput
serialisation    -> P7 well below P9b: threads wait on each other, not on memory
allocator        -> P7r scales where P7 does not, and P8b barely scales: the wait is allocation
```

The tool printed a different rule before 09-18. Its "P7 scales poorly → per-open
cost dominates" line was wrong: without P9b it could not tell a memory-bound
ceiling from a serialising one.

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

**This run caught the machine in a slow state.** Two days later, the same box,
the same corpus shape and **the same `%TEMP%` directory** gave P3 ≈ 124 µs, not
222. The directory's AV policy therefore does not explain the difference.
Checked on 09-18: the Defender engine was unchanged (1.1.26080.3), signatures had
had their routine daily update on 09-17, and no Windows hotfixes had been
installed since 09-15. **The machine had been rebooted the morning of 09-18**;
its uptime on 09-16 is unknown, and power source, free memory and background
load were not recorded either. A reboot is the leading candidate, not a
confirmed cause. Treat this run's absolute numbers as one sample of a moving
target; the 09-18 runs below are the reference.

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

## Linux measurement (2026-09-18)

Ubuntu, kernel 7.0.0-30-generic, Intel i7-8665U (4 cores / 8 threads, 15 W
mobile part, `powersave` governor), 30 GiB RAM, NVMe, ext4 `rw,relatime`. The
same 600 × 512 KiB synthetic corpus, 300 MiB total, placed on **ext4 — not
`/tmp`**, which is tmpfs on this box and would have measured RAM rather than a
filesystem. Run before P8/P9 existed.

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

### Linux, with the controls (2026-09-18, later)

The same box and corpus, the rebuilt tool, the machine idle (load 0.1). Three
runs with P8/P9, then three more with P8b/P3r/P7r as well; the ranges cover all
of them:

| phase | Linux | Windows 09-18 (`C:\dev\tmp`) |
|---|---|---|
| P3 gateway read, µs | 46–52 | 101–124 |
| P6 one handle, MiB/s | 13130–14186 | 5482–5647 |
| P7 8 threads, MiB/s | 20293–25890 | 4533–4900 |
| P8 alloc + touch, µs | **8–11** | **31–32** |
| P9 memcpy, MiB/s | **14375–16157** | **14719–14892** |
| P9b memcpy 8 threads, MiB/s | 14155–15901 | 23632–24092 |
| P6 / P9 | **81–93 %** | **37–38 %** |
| P8b 8 threads over P8 | 2.9–3.4× | *not run* |
| P3r reused buffer, µs | 39–44 | *not run* |
| P7r over P3r | 1.9–2.2× | *not run* |
| P7 over P3 | 2.3–2.5× | 0.9–1.5× |

What this settles:

- **Memory speed is equal.** P9 is ~15 000 MiB/s on both machines, so the
  earlier claim that the Windows box has the faster memory was wrong. It is
  also not needed: finding 2 rests on each machine's P6 against its own P9, and
  Linux reads from its page cache at 81–93 % of memcpy speed where Windows
  manages 37–38 %.
- **Allocation is ~3.5× dearer on Windows** (P8 32 µs vs 9 µs), and on Linux it
  is the zeroing of a recycled heap block (see Notes). Reusing the buffer saves
  15–20 % of a Linux read (P3 → P3r, 8–10 µs), which matches P8, so P8 is a fair
  price for what reuse would save.
- **On Linux, threads do not wait on allocation.** P8b scales 2.9–3.4× on 4
  physical cores, and P7r scales no better than P7 (1.9–2.2× against 2.3–2.5×).
  This is the expected Linux answer, and the baseline for the Windows run.
- **P9b is not a ceiling on this box.** It does not scale at all
  (~15 000 MiB/s with 8 threads, the same as with one), and P7 beats it by up to
  77 %. See Notes. The Windows P9b did scale (1.6×), so finding 1's contrast on
  Windows stands, but "21 % of the bandwidth that is there" should be read as
  an order of magnitude, not a measurement of a true ceiling.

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

## Windows A/B: AV path policy, plus a memory-speed baseline (2026-09-18)

`C:\dev` is expected to carry a different AV policy from `%TEMP%`. Two identical
600 × 512 KiB corpora were generated, one in each location
(`%TEMP%\…\scratchpad\corpus` and `C:\dev\tmp\readbench-corpus`). They were run
alternately — `%TEMP%`, `C:\dev\tmp`, `%TEMP%`, `C:\dev\tmp`, twice over — so
drift in background load or thermals hits both sides equally.

Hardware — **the stronger of the two machines**:

```
CPU    : Intel Xeon W-10885M, 8 cores / 16 threads, 45 W mobile workstation, L3 16 MiB
RAM    : 32 GiB, 2 modules, DDR4-2933; 9.9 GiB free at the time
Power  : on AC, "Balanced" scheme
```

Mean µs per file unless marked; 4 runs per location for P1–P7, 2 for P8/P9:

| phase | `%TEMP%` | `C:\dev\tmp` | effect of `C:\dev` |
|---|---|---|---|
| P1 open only | 30 | 22 | **−8 µs (−25 %)**, every run |
| P2 open + stat | 47 | 40 | −7 µs |
| P4a open | 37 | 29 | −8 µs |
| P3 gateway read | 124 | 108 | −16 µs (−13 %); noisy: 115–138 vs 101–124 |
| P4c first 64 KiB | 14 | 12 | ≈ |
| P4d remaining bytes | 50 | 44 | ≈ (one outlier run in `%TEMP%`) |
| P5 re-read, same handle | 40 | 38 | ≈ |
| P6 one handle, MiB/s | 5913 | 5647 | ≈ |
| P7 8 threads, MiB/s | 4956 | 4900 | ≈ |
| P7 scaling vs 1 thread | 1.1–1.5× | 0.9–1.4× | ≈ |
| P8 alloc + touch, no I/O | 32 | 32 | control: equal, as it must be |
| P9 memcpy, MiB/s | 13766 | 14892 | control |
| P9b memcpy 8 threads, MiB/s | 24092 | 23632 | control |

**The `C:\dev` policy moves the open and nothing else.** It saves ~8 µs per open,
about 13 % of a gateway read. Everything downstream of the open is identical in
both locations. A 22 µs open under `C:\dev` is still ~20× Linux, so `C:\dev` is
not a filter-free path. It may be that only Defender's scan is excluded while
other filters stay, or that `C:\dev` is merely scanned more lightly;
`fltmc filters` and the exclusion list would say which.

One representative run, `C:\dev\tmp`:

```
phase                        files   wall_ms   mean_us    p50_us    p95_us    p99_us      MiB/s
P1 open only                   600        21        22        22        27        46        0.0
P2 open + stat                 600        24        39        39        41        57    12469.2
P3 gateway read (whole)        600        61       101        97       130       198     4888.9
P4a   open                     600        17        28        27        44        65        0.0
P4b   stat                     600         5         7         7         8        25        0.0
P4c   first 64 KiB             600         8        12        12        18        33     4943.3
P4d   remaining bytes          600        26        43        39        72        99     9966.6
P5 re-read, same handle       1800       119        33        26        53        88     7579.2
P6 one big file, 1 MiB         300        55       181       172       236       340     5482.4
P7 parallel (--threads)        600        66       838       811      1432      1703     4532.9
P8 alloc+touch, no I/O         600        19        31        10        79        82    15833.6
P9 memcpy, 1 MiB               300        20        67        67        76        94    14719.4
P9b memcpy (--threads)         304        13       264       257       410       464    23874.1

  alloc + page faults alone: 31 us of the 101 us gateway read (31%)
  8 threads gave 0.9x the single-threaded file rate
  page cache -> user, one handle: 5482 MiB/s vs bare memcpy 14719 MiB/s (37% of memory speed)
  8 threads: files 4533 MiB/s vs bare memcpy 23874 MiB/s (19% of memory speed)
```

## What the numbers say

Linux against the 09-18 Windows reference (`C:\dev\tmp`, the better of the two
Windows locations). The 09-16 column is shown to make the drift visible.

| phase | Linux | Windows 09-16 | Windows 09-18 | Windows / Linux (09-18) |
|---|---|---|---|---|
| P4a open, µs | 1 | 58 | 29 | **~29×** |
| P4c first 64 KiB, µs | 4 | 24 | 12 | 3× |
| P4d remaining bytes, µs | 27 | 83 | 44 | 1.6× |
| **P3 gateway read, µs** | **45** | 222 | **108** | **2.4×** |
| P6 one handle, MiB/s | 13552 | 3186 | 5647 | 2.4× slower |
| **P7 per file, 8 threads, µs** | **147** | 824 | **788** | **5.4×** |
| P7 aggregate, MiB/s | 25792 | 4644 | 4900 | 5.3× slower |
| P8 alloc + touch, µs | 9 | — | 32 | 3.5× |
| P9 memcpy, MiB/s | 15400 | — | 14892 | ≈ equal |
| P9b memcpy 8 threads, MiB/s | 15000 | — | 23632 | not comparable: no ceiling on Linux |

Linux P8/P9/P9b are the medians of the later runs in
[Linux, with the controls](#linux-with-the-controls-2026-09-18-later); the rest
of the Linux column is the first run, unchanged.

Five findings, in order of size:

1. **Concurrent reads serialise on Windows — the largest multiplier.** Eight
   threads reading different files get 0.9–1.5× the single-thread rate and
   reach 4.9 GiB/s. The same eight threads memcpy at 23.6 GiB/s, so file reads
   use **21 % of the bandwidth that is there**. Linux's P7 runs at 20 000–26 000
   MiB/s on memory of the same single-thread speed. The earlier conclusion that
   "poor P7 scaling is evidence of nothing, page-cache reads are memory-bound"
   is not confirmed for Linux either — its P9b turned out not to be a ceiling —
   and it does **not** hold for Windows, which is nowhere near its memory
   ceiling. Something makes concurrent cached reads of *different files* wait on
   each other.

   Two candidates, not yet separated. One is the file path below user mode: a
   filter, or the cache manager. The other is the **allocator**: every P7 read
   allocates, faults and frees a fresh 512 KiB buffer, and threads of one
   Windows process doing that at once can queue on the process's address-space
   lock and on the TLB flushes each free sends to the other cores. P9b reuses
   its buffers, so it cannot see this. The arithmetic leaves room for it:
   8 threads at 788 µs per file is ~98 µs per file of throughput, the same as
   one thread doing everything, so nearly the *whole* per-file cost is
   serialised. The open alone (29 µs) would still allow ~3.5×. P7r and P8b
   decide it.

2. **Per-byte cost is the Windows read path, not the hardware.** Both boxes
   memcpy at ~15 000 MiB/s single-threaded. Linux reads from its page cache at
   81–93 % of that; Windows reads from its own at ~5 600 MiB/s, **38 % of its
   memory speed**. The earlier README could not separate "AV
   scanning read data / another filter / memory bandwidth"; P9 removes memory
   bandwidth. What is left is either a filter that sits on the cached-read path
   or the cache manager itself. User mode cannot tell those two apart; see Still
   open.

3. **Opening a file costs ~29× more on Windows** (29 µs vs 1 µs), and is the
   only cost the AV path policy moved.

4. **Neither (1) nor (2) moved between `%TEMP%` and `C:\dev\tmp`.** Whatever
   distinguishes those two policies touches the open only. That does not prove
   a real Defender exclusion would leave (1) and (2) alone — it is not known what
   `C:\dev`'s policy actually is — but it is the evidence at hand.

5. **A third of a Windows gateway read is allocation, not I/O.** P8 allocates,
   faults and frees a 512 KiB buffer with no file involved: 32 µs of the 108 µs
   P3, identical in both locations. It is bimodal (p50 10 µs, p95 ~80 µs). This
   cost is in the gateway's own code — `FileSlice::read_vec` allocates a fresh
   buffer per instance — so it is the one lever that does not depend on IT
   policy. **It is largely Windows-specific: Linux's P8 is 8–11 µs**, ~3.5×
   less. glibc adapts its mmap threshold after the first free and then recycles
   such buffers from the heap, zeroing them. Why Windows pays more is not
   established: the bimodal P8 (p50 10 µs, p95 ~80 µs) says its heap does *not*
   hand out fresh `VirtualAlloc` pages every time, since 128 fresh page faults
   cannot fit in 10 µs. The slow mode looks like fresh pages, the fast one like
   a recycled block being zeroed.

### Which multiplier applies in the field

A single retrieve reads its instances one after another (see
[Background](#background-what-the-gateway-does-per-instance)), so **one retrieve
is P3: 2.4× today**, 4.9× in the 09-16 machine state. **Several retrieves at
once are P7: 5.4×**, and they gain nothing from running in parallel on
Windows. If DICOMBrowser issues retrieves concurrently — several associations,
or parallel per-series WADO requests — P7 alone accounts for the reported 4–5×.
If it issues one at a time, the field gap should vary with the machine's state,
between roughly 2.4× and 4.9×. The dashboard's concurrent-operation count during
a load would say which.

### What an AV exclusion should now be expected to recover

The measured policy difference recovered ~13 % of a single-threaded read and
none of the concurrent-read ceiling. The earlier estimate of "a third to a half
of the gap" was based on open + stat share alone. It should be revised down
unless a proper exclusion turns out to affect (1) or (2), which the `C:\dev` A/B
gave no sign of.

## Still open

In rough order of value:

- **Windows: run P8b, P3r, P7r.** Rebuild (the source changed) and run the
  same command as the 09-18 A/B, a few times:

  ```powershell
  .\target\release\readbench.exe --dir C:\dev\tmp\readbench-corpus --threads 8
  ```

  The last lines of the interpretation answer it. If P7r scales well past P7's
  0.9–1.5× and P8b barely scales, finding 1 is the allocator — a gateway-side
  fix, no IT involved, and it would also make parallel reads within one
  retrieve pay off on Windows. If P7r is as flat as P7, the wait is in the file
  path and the `wpr` trace below is the next step. P3r against P3 prices what
  buffer reuse would save a single retrieve.

- **Does Windows read cost grow with uptime?** P3 halved between 09-16 and a
  fresh boot on 09-18, with directory, engine and hardware held constant. For a
  gateway that runs as a service for weeks, a doubling with uptime would matter
  more than any path policy. But every phase moved by a similar factor between
  those dates, including P6, which involves no open and no per-file allocation
  (3186 → 5913 MiB/s). That fits a change in CPU clocks or power state (battery,
  power plan, thermals) at least as well as it fits anything building up in a
  filter. So the test must log power state too, and use P9 as its control: if
  memcpy slows along with the reads, it is the machine, not the file path. Run
  daily on the same corpus *without rebooting*:

  ```powershell
  .\target\release\readbench.exe --dir C:\dev\tmp\readbench-corpus --threads 8
  (Get-Date) - (Get-CimInstance Win32_OperatingSystem).LastBootUpTime
  [math]::Round((Get-CimInstance Win32_OperatingSystem).FreePhysicalMemory/1MB,1)
  (Get-CimInstance Win32_Battery).BatteryStatus   # 2 = on AC
  powercfg /getactivescheme
  ```
- **Windows, elevated: which driver is it?** Both of these need admin:

  ```powershell
  fltmc filters
  Get-MpPreference | Select-Object ExclusionPath, ExclusionExtension, ExclusionProcess
  ```

  The exclusion list also answers whether `C:\dev` is excluded at all. To
  attribute findings 1 and 2 to a specific driver, trace a P7 run with
  `wpr -start CPU -start FileIO`, run readbench, then `wpr -stop readbench.etl`.
  Open it in WPA and look at CPU stacks by module. Time in a vendor `.sys` points
  to a filter; time in `ntoskrnl` `Cc*` points to the cache manager.
- **A clean Windows control.** The same readbench on a Windows machine with no
  corporate EDR/AV stack — a personal box or a fresh VM on comparable hardware.
  If P6 approaches P9 and P7 scales there, findings 1 and 2 belong to the
  corporate filter stack. If not, they belong to Windows itself, and the answer
  to IT is different.
- **Does DICOMBrowser retrieve concurrently?** Decides whether P3 or P7 models
  the field. See [Which multiplier applies](#which-multiplier-applies-in-the-field).
- **Windows against the real archive**, sized to stay in page cache (`--limit
  250`; 2000 real instances is ~6.5 GiB, which stops being a page-cache
  measurement):

  ```powershell
  .\target\release\readbench.exe --dir C:\path\to\dicom-archive --limit 250 --threads 8 --no-concat
  ```

## If exclusions turn out not to be obtainable

Two code-side levers:

- **Buffer reuse.** P8 is 32 µs of every Windows read against 9 µs on Linux, and
  it lives in `FileSlice::read_vec`, which allocates a fresh buffer per
  instance — and per 1 MiB chunk when a large instance is streamed, so for big
  RT Doses the cost scales with bytes. Reusing buffers, or an allocator that
  retains large blocks, targets it directly. On Linux, reuse saved 15–20 % of a
  read. Wait for the Windows P3r/P7r before starting: they price the
  single-retrieve saving and say whether it also removes finding 1, which would
  make this the largest lever available.
- **Container packing.** Storing a series in one file cuts the open count by the
  series size. It addresses finding 3 only: ~29 µs of ~108 µs per instance on
  Windows, nearly nothing on Linux, where cache residency is worth 160×. It does
  not touch findings 1 and 2, because P6 already reads through a single handle
  and is still at 38 % of memory speed. This is a storage-layout change with a
  capped payoff; still not the place to start.

## Notes

- Its `Cargo.toml` declares an empty `[workspace]` on purpose, so Cargo does not
  search upward and the gateway's dependency tree — including the egui/eframe
  GUI binaries, which want X11/Wayland development headers — is never resolved.
  `cargo build --release` in this directory needs nothing but a toolchain.
- P6 writes `_readbench_concat.bin` into `--dir` and deletes it afterwards; it
  needs free space equal to the corpus. `--no-concat` skips it, `--keep-concat`
  leaves it behind.
- P9 allocates a source buffer the size of the corpus, so the run needs that
  much free RAM on top of the page cache the corpus occupies. It also needs the
  corpus to be *large*: at `--limit 50` (25 MiB), P9b read 9.6 GiB/s against
  24 GiB/s at 300 MiB, because thread start-up dominates a copy that short. For
  the memory-speed comparison, use the 300 MiB synthetic corpus. A small real
  archive set measures P1–P7 fine but under-reports P9/P9b.
- `--generate` skips any file already present at the right size, so re-running
  it against an existing corpus is cheap.
- The first P3 pass is run and discarded as a warm-up; steady-state cost is the
  question, and the first touch carries the page-cache fill on both platforms.
- **P4a–d do not sum to P3.** P3 drops its buffer inside the timed block, P4
  after its timers stop, and P4 allocates before them. What that allocation
  costs depends on the allocator's state. `vec![0u8; len]` asks for zeroed
  memory: served as fresh pages (`VirtualAlloc`, or glibc `mmap` before its
  threshold adapts) nothing is zeroed up front and the page faults land on first
  touch, *inside* the P4c/P4d read timers. Served from a recycled heap block,
  the allocator zeroes it explicitly (`HEAP_ZERO_MEMORY` on Windows, `calloc`'s
  memset in glibc). Linux's 8–11 µs P8 is that memset; Windows' bimodal P8
  suggests it takes both paths. P8 prices allocate + zero-or-fault + free on
  its own either way.
- **P9b is not a reliable ceiling.** On the Linux box it does not scale at all
  (~15 000 MiB/s with 8 threads, as with one) while P7 reaches 20 000–26 000.
  glibc's non-temporal stores are not the cause: its threshold is 4 MiB, above
  P9's 1 MiB copies, and raising it to 1 GiB changed nothing. An unconfirmed
  suspect is the 1 MiB destination per thread, the size of that CPU's L2, where
  P7's 512 KiB buffers fit. Until explained, compare P7 against P3 (scaling)
  rather than against P9b (a ceiling).
- **P5 is not a clean per-byte number.** Its first repetition faults in a fresh
  buffer, and repetitions 2–3 re-read 512 KiB that is now resident in the CPU's
  L3 cache, far faster than DRAM. Use P6 against P9 for per-byte cost.
- **Windows numbers drift with machine state.** P3 was 222 µs on 09-16 and
  101–138 µs on 09-18, same box, same corpus. Compare Windows locations only
  within one session, run alternately, and record power source and load
  alongside.
- `/tmp` is tmpfs on many Linux boxes, so a corpus generated there measures RAM,
  not a filesystem, and is not comparable to a Windows `%TEMP%` run on disk.
  Measured for contrast on the Linux box, tmpfs was *slower* than ext4 for the
  same corpus (P3 64 µs vs 45 µs) — no readahead, and page faults on first touch.
