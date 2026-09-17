# readbench — where the archive's file-read time actually goes

A standalone, std-only benchmark that reproduces the archive's per-instance read
path and splits it into phases. It exists to answer one question:

> The dashboard's performance tab shows file reads as the largest part of gateway
> time, and loading the same data is 4–5× slower on a corporate Windows box than
> on a bare-metal Linux box at home. Everything is localhost, no SMB, and the
> timing stays constant across repeated runs, so it is not a cold/warm cache
> artefact. Why would *reading* be slow?

## Status: half-finished

The Windows side is measured (below). **The Linux side is not.** That is the
next step, and it is why this was committed rather than left in a scratch
directory.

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

## Next step — run this on Linux

```bash
cd tools/readbench
cargo build --release

# same synthetic corpus as the Windows run, for a like-for-like comparison
./target/release/readbench --dir /tmp/corpus --generate 600 --size 524288 --threads 8

# and against the real archive
./target/release/readbench --dir /path/to/dicom-archive --limit 2000 --threads 8
```

Then re-run on Windows against the **real** archive directory rather than
`%TEMP%`, which may carry different exclusion policy:

```powershell
.\readbench.exe --dir C:\path\to\dicom-archive --limit 2000 --threads 8
```

### What to compare

**P4a (open) is the headline.** A cached `open()` on ext4 is typically 1–3 µs
against the 58 µs measured on Windows. If Linux lands there while P5 and P6 stay
within ~1.5× of the Windows numbers, the diagnosis is confirmed: the cost is the
filter stack, not the gateway, and no code change will recover it. The fix is an
AV exclusion for the archive directory and the gateway process.

Keep the corpus size well under RAM on both boxes so the comparison stays a
page-cache-to-page-cache one; otherwise P6 measures the SSD and the platforms
are no longer comparable.

## If exclusions turn out not to be obtainable

P6 shows that pulling the same bytes through a single open is meaningfully
faster than file-by-file. Packing a series into one container file would cut the
open count by the series size — a storage-layout change, and only worth
designing once the Linux numbers confirm the per-open diagnosis. Do not start
there.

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
