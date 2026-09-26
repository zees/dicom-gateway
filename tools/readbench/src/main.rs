/*
 * DICOM Gateway: A DICOM gateway translating DIMSE <-> DICOMWeb
 * Copyright (C) 2026 IHE-RO Tooling Group
 *
 * This program is free software: you can redistribute it and/or modify
 * it under the terms of the GNU Affero General Public License as published by
 * the Free Software Foundation, version 3.
 *
 * This program is distributed in the hope that it will be useful,
 * but WITHOUT ANY WARRANTY. See the GNU Affero General Public License
 * for more details (https://www.gnu.org/licenses/).
 */
//! Where does a per-instance file read actually spend its time?
//!
//! Mirrors the archive's read path (`archive::part10::open_instance_payload`:
//! `File::open` + `metadata()` + one positional read of the whole file, via
//! `backend::payload::FileSlice`) and splits it into the phases that tell apart
//! the two candidate explanations for a platform gap in the dashboard's file
//! phase:
//!
//!   * per-OPEN cost (AV minifilter scanning on IRP_MJ_CREATE, filter stack) --
//!     shows up in P1/P4a and in the gap between P3 and P6.
//!   * per-BYTE cost -- P6 against P9, a bare memcpy of the same volume, which
//!     separates the read path from the machine's memory speed.
//!
//! Plus two costs neither explanation covered: serialisation of concurrent
//! reads (P7 against P9b), and the per-instance buffer allocation (P8).
//!
//! No dependencies, std only: build and run the identical source on both boxes.
//! See README.md for the measurements this was written to explain.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const KIB: usize = 1024;
const MIB: usize = 1024 * 1024;
/// Matches `backend::payload::FILE_CHUNK`.
const FILE_CHUNK: usize = MIB;
/// Header probe in `archive::part10` -- the read that precedes a streamed send.
const HEADER_PROBE: usize = 64 * KIB;

// ---------------------------------------------------------------- positional read
// Same cfg split the gateway uses: pread on unix, seek_read on windows.

#[cfg(unix)]
fn read_exact_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(file, buf, offset)
}

#[cfg(windows)]
fn read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        match file.seek_read(buf, offset) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => {
                buf = &mut buf[n..];
                offset += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- stats

/// Microsecond samples, reported as the distribution rather than a mean --
/// an AV scan cache makes the tail the interesting part.
struct Stats {
    label: &'static str,
    n: usize,
    bytes: u64,
    wall: Duration,
    samples: Vec<u64>,
}

impl Stats {
    fn new(label: &'static str) -> Self {
        Stats { label, n: 0, bytes: 0, wall: Duration::ZERO, samples: Vec::new() }
    }

    fn pct(&self, sorted: &[u64], p: f64) -> u64 {
        if sorted.is_empty() {
            return 0;
        }
        let idx = ((sorted.len() - 1) as f64 * p).round() as usize;
        sorted[idx]
    }

    fn mean(&self) -> u64 {
        if self.samples.is_empty() {
            0
        } else {
            self.samples.iter().sum::<u64>() / self.samples.len() as u64
        }
    }

    fn row(&self) -> String {
        let mut s = self.samples.clone();
        s.sort_unstable();
        let secs = self.wall.as_secs_f64();
        let mbs = if secs > 0.0 { (self.bytes as f64 / (1024.0 * 1024.0)) / secs } else { 0.0 };
        let per_s = if secs > 0.0 { self.n as f64 / secs } else { 0.0 };
        format!(
            "{:<26} {:>7} {:>9.0} {:>9} {:>9} {:>9} {:>9} {:>10.1} {:>9.0}",
            self.label,
            self.n,
            secs * 1000.0,
            self.mean(),
            self.pct(&s, 0.50),
            self.pct(&s, 0.95),
            self.pct(&s, 0.99),
            mbs,
            per_s,
        )
    }
}

fn header() -> String {
    format!(
        "{:<26} {:>7} {:>9} {:>9} {:>9} {:>9} {:>9} {:>10} {:>9}",
        "phase", "files", "wall_ms", "mean_us", "p50_us", "p95_us", "p99_us", "MiB/s", "files/s"
    )
}

// ---------------------------------------------------------------- file discovery

fn collect_files(dir: &Path, out: &mut Vec<PathBuf>, limit: usize) -> io::Result<()> {
    if out.len() >= limit {
        return Ok(());
    }
    let mut dirs = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        if ty.is_dir() {
            dirs.push(entry.path());
        } else if ty.is_file() {
            out.push(entry.path());
            if out.len() >= limit {
                return Ok(());
            }
        }
    }
    for d in dirs {
        collect_files(&d, out, limit)?;
        if out.len() >= limit {
            return Ok(());
        }
    }
    Ok(())
}

/// Deterministic filler; compressible data would let a compressing filesystem
/// or a dedup layer distort throughput, so this is cheap but not constant.
fn filler(seed: u64, len: usize) -> Vec<u8> {
    let mut v = Vec::with_capacity(len);
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    while v.len() < len {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        v.extend_from_slice(&x.to_le_bytes());
    }
    v.truncate(len);
    v
}

/// Write `count` files of `size` bytes shaped like an archive: a Part-10-ish
/// preamble and a `.dcm` name, so the extension and magic look like real
/// instances to an AV engine, which can change whether it scans them.
fn generate(dir: &Path, count: usize, size: usize) -> io::Result<()> {
    use std::io::Write;
    std::fs::create_dir_all(dir)?;
    for i in 0..count {
        let sub = dir.join(format!("series{:03}", i / 200));
        std::fs::create_dir_all(&sub)?;
        let path = sub.join(format!("instance{:06}.dcm", i));
        if path.metadata().map(|m| m.len() as usize == size).unwrap_or(false) {
            continue; // already there at the right size
        }
        let mut f = File::create(&path)?;
        let mut buf = vec![0u8; 128];
        buf.extend_from_slice(b"DICM");
        buf.extend_from_slice(&filler(i as u64, size.saturating_sub(132)));
        buf.truncate(size);
        f.write_all(&buf)?;
        f.sync_all()?;
    }
    Ok(())
}

// ---------------------------------------------------------------- phases

/// P1: `File::open` and nothing else. An on-access scanner that hooks
/// IRP_MJ_CREATE bills the whole scan here.
fn p1_open_only(files: &[PathBuf]) -> Stats {
    let mut st = Stats::new("P1 open only");
    let start = Instant::now();
    for p in files {
        let t = Instant::now();
        let f = File::open(p);
        st.samples.push(t.elapsed().as_micros() as u64);
        if f.is_ok() {
            st.n += 1;
        }
    }
    st.wall = start.elapsed();
    st
}

/// P2: open + `metadata()` -- the gateway needs the length before it reads.
fn p2_open_stat(files: &[PathBuf]) -> Stats {
    let mut st = Stats::new("P2 open + stat");
    let start = Instant::now();
    for p in files {
        let t = Instant::now();
        if let Ok(f) = File::open(p) {
            if let Ok(m) = f.metadata() {
                st.bytes += m.len();
                st.n += 1;
            }
        }
        st.samples.push(t.elapsed().as_micros() as u64);
    }
    st.wall = start.elapsed();
    st
}

/// P3: the gateway's own shape -- open, stat, one positional read of the whole
/// file. This is what the dashboard's file phase is made of.
fn p3_gateway(files: &[PathBuf]) -> Stats {
    let mut st = Stats::new("P3 gateway read (whole)");
    let start = Instant::now();
    for p in files {
        let t = Instant::now();
        if let Ok(f) = File::open(p) {
            if let Ok(m) = f.metadata() {
                let len = m.len() as usize;
                let mut buf = vec![0u8; len];
                if read_exact_at(&f, &mut buf, 0).is_ok() {
                    st.bytes += len as u64;
                    st.n += 1;
                    std::hint::black_box(&buf[..1.min(buf.len())]);
                }
            }
        }
        st.samples.push(t.elapsed().as_micros() as u64);
    }
    st.wall = start.elapsed();
    st
}

/// P4: the same work, but timed per sub-step, so the cost can be attributed to
/// open / stat / first read / remaining bytes rather than to "the read".
struct Split {
    open: Stats,
    stat: Stats,
    head: Stats,
    tail: Stats,
}

fn p4_split(files: &[PathBuf]) -> Split {
    let mut sp = Split {
        open: Stats::new("P4a   open"),
        stat: Stats::new("P4b   stat"),
        head: Stats::new("P4c   first 64 KiB"),
        tail: Stats::new("P4d   remaining bytes"),
    };
    for p in files {
        let t = Instant::now();
        let Ok(f) = File::open(p) else { continue };
        sp.open.samples.push(t.elapsed().as_micros() as u64);
        sp.open.n += 1;

        let t = Instant::now();
        let Ok(m) = f.metadata() else { continue };
        sp.stat.samples.push(t.elapsed().as_micros() as u64);
        sp.stat.n += 1;

        let len = m.len() as usize;
        let head = HEADER_PROBE.min(len);
        let mut buf = vec![0u8; head];
        let t = Instant::now();
        let ok = read_exact_at(&f, &mut buf, 0).is_ok();
        sp.head.samples.push(t.elapsed().as_micros() as u64);
        if ok {
            sp.head.n += 1;
            sp.head.bytes += head as u64;
        }

        if len > head {
            let mut rest = vec![0u8; len - head];
            let t = Instant::now();
            let ok = read_exact_at(&f, &mut rest, head as u64).is_ok();
            sp.tail.samples.push(t.elapsed().as_micros() as u64);
            if ok {
                sp.tail.n += 1;
                sp.tail.bytes += rest.len() as u64;
            }
            std::hint::black_box(&rest[..1.min(rest.len())]);
        }
    }
    // The sub-phases share one pass; give each its own share for the rate
    // columns, so MiB/s reads per-phase rather than per-pass.
    for s in [&mut sp.open, &mut sp.stat, &mut sp.head, &mut sp.tail] {
        s.wall = Duration::from_micros(s.samples.iter().sum());
    }
    sp
}

/// P5: re-read the same bytes from an already-open handle. Per-byte cost only:
/// no CreateFile, so no scan-on-open. If P5 is fast and P3 is slow, the cost is
/// in the open, not in the data.
fn p5_reread(files: &[PathBuf], reps: usize) -> Stats {
    let mut st = Stats::new("P5 re-read, same handle");
    let start = Instant::now();
    for p in files {
        let Ok(f) = File::open(p) else { continue };
        let Ok(m) = f.metadata() else { continue };
        let len = m.len() as usize;
        let mut buf = vec![0u8; len];
        for _ in 0..reps {
            let t = Instant::now();
            if read_exact_at(&f, &mut buf, 0).is_ok() {
                st.bytes += len as u64;
                st.n += 1;
                std::hint::black_box(&buf[..1.min(buf.len())]);
            }
            st.samples.push(t.elapsed().as_micros() as u64);
        }
    }
    st.wall = start.elapsed();
    st
}

/// P6: one large file holding the same total bytes, read in FILE_CHUNK pieces.
/// Throughput with a single open -- the per-file overhead removed.
fn p6_concat(path: &Path) -> io::Result<Stats> {
    let mut st = Stats::new("P6 one big file, 1 MiB");
    let f = File::open(path)?;
    let len = f.metadata()?.len();
    let mut buf = vec![0u8; FILE_CHUNK];
    let start = Instant::now();
    let mut pos = 0u64;
    while pos < len {
        let n = FILE_CHUNK.min((len - pos) as usize);
        let t = Instant::now();
        read_exact_at(&f, &mut buf[..n], pos)?;
        st.samples.push(t.elapsed().as_micros() as u64);
        st.bytes += n as u64;
        st.n += 1;
        pos += n as u64;
        std::hint::black_box(&buf[0]);
    }
    st.wall = start.elapsed();
    Ok(st)
}

/// Build the P6 file by concatenating the corpus.
fn build_concat(files: &[PathBuf], out: &Path) -> io::Result<u64> {
    use std::io::Write;
    let mut w = io::BufWriter::with_capacity(4 * MIB, File::create(out)?);
    let mut total = 0u64;
    for p in files {
        let data = std::fs::read(p)?;
        total += data.len() as u64;
        w.write_all(&data)?;
    }
    w.flush()?;
    w.into_inner()?.sync_all()?;
    Ok(total)
}

/// P7: the gateway shape again, across `threads` threads -- the archive reads
/// on a blocking pool, so what matters in production is whether per-file cost
/// parallelises. A scanner that serialises on one engine will not scale here.
fn p7_parallel(files: &[PathBuf], threads: usize) -> Stats {
    let mut st = Stats::new("P7 parallel (--threads)");
    let chunk = files.len().div_ceil(threads.max(1));
    let start = Instant::now();
    let results: Vec<(usize, u64, Vec<u64>)> = std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for part in files.chunks(chunk.max(1)) {
            handles.push(scope.spawn(move || {
                let mut n = 0usize;
                let mut bytes = 0u64;
                let mut samples = Vec::with_capacity(part.len());
                for p in part {
                    let t = Instant::now();
                    if let Ok(f) = File::open(p) {
                        if let Ok(m) = f.metadata() {
                            let len = m.len() as usize;
                            let mut buf = vec![0u8; len];
                            if read_exact_at(&f, &mut buf, 0).is_ok() {
                                bytes += len as u64;
                                n += 1;
                                std::hint::black_box(&buf[..1.min(buf.len())]);
                            }
                        }
                    }
                    samples.push(t.elapsed().as_micros() as u64);
                }
                (n, bytes, samples)
            }));
        }
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    st.wall = start.elapsed();
    for (n, bytes, samples) in results {
        st.n += n;
        st.bytes += bytes;
        st.samples.extend(samples);
    }
    st
}

/// P8: allocate a buffer the size of each file, touch every page, free it -- no
/// I/O at all. P3 and P4c/P4d/P5 all read into a fresh `vec![0u8; len]`; above
/// the allocator's mmap / VirtualAlloc threshold that hands back demand-zero
/// pages, so they pay page faults on first touch inside their read timers. This
/// phase prices that part alone, so it can be kept apart from the filter stack.
fn p8_alloc_touch(files: &[PathBuf]) -> Stats {
    const PAGE: usize = 4096;
    let mut st = Stats::new("P8 alloc+touch, no I/O");
    let lens: Vec<usize> = files.iter().filter_map(|p| p.metadata().ok()).map(|m| m.len() as usize).collect();
    let start = Instant::now();
    for &len in &lens {
        let t = Instant::now();
        {
            let mut buf = vec![0u8; len];
            let mut i = 0;
            while i < len {
                buf[i] = 1;
                i += PAGE;
            }
            std::hint::black_box(&buf[..1.min(len)]);
        }
        st.samples.push(t.elapsed().as_micros() as u64);
        st.bytes += len as u64;
        st.n += 1;
    }
    st.wall = start.elapsed();
    st
}

/// P9: stream `total` bytes through memcpy in FILE_CHUNK pieces, no I/O --
/// P6's copy out of the page cache, minus the page cache; P9b is the same
/// spread over `threads`, P7's counterpart. The source is as large as the
/// corpus so it streams from DRAM, as P6 does, rather than from a CPU cache. If
/// P6/P7 land near these, per-byte cost is the machine's memory bandwidth and
/// no filter or policy change will move it.
fn p9_memcpy(total: usize, threads: usize) -> (Stats, Stats) {
    let src = vec![1u8; total];

    let mut single = Stats::new("P9 memcpy, 1 MiB");
    let mut dst = vec![1u8; FILE_CHUNK];
    let start = Instant::now();
    for part in src.chunks(FILE_CHUNK) {
        let t = Instant::now();
        dst[..part.len()].copy_from_slice(part);
        std::hint::black_box(&dst[0]);
        single.samples.push(t.elapsed().as_micros() as u64);
        single.bytes += part.len() as u64;
        single.n += 1;
    }
    single.wall = start.elapsed();

    let mut par = Stats::new("P9b memcpy (--threads)");
    let per = total.div_ceil(threads.max(1)).max(1);
    let start = Instant::now();
    let results: Vec<(usize, u64, Vec<u64>)> = std::thread::scope(|scope| {
        let handles: Vec<_> = src
            .chunks(per)
            .map(|slab| {
                scope.spawn(move || {
                    let mut dst = vec![1u8; FILE_CHUNK];
                    let mut samples = Vec::new();
                    let mut bytes = 0u64;
                    for part in slab.chunks(FILE_CHUNK) {
                        let t = Instant::now();
                        dst[..part.len()].copy_from_slice(part);
                        std::hint::black_box(&dst[0]);
                        samples.push(t.elapsed().as_micros() as u64);
                        bytes += part.len() as u64;
                    }
                    (samples.len(), bytes, samples)
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    par.wall = start.elapsed();
    for (n, bytes, samples) in results {
        par.n += n;
        par.bytes += bytes;
        par.samples.extend(samples);
    }
    (single, par)
}

/// P8b: P8 spread over `threads`. On Windows, threads of one process that
/// allocate, fault and free large blocks at once can queue on the process's
/// address-space lock and on the TLB flushes a free sends to the other cores.
/// If this does not scale, P7 cannot either, whatever the file path does.
fn p8b_alloc_touch_parallel(files: &[PathBuf], threads: usize) -> Stats {
    const PAGE: usize = 4096;
    let mut st = Stats::new("P8b alloc+touch (--threads)");
    let lens: Vec<usize> = files.iter().filter_map(|p| p.metadata().ok()).map(|m| m.len() as usize).collect();
    let chunk = lens.len().div_ceil(threads.max(1)).max(1);
    let start = Instant::now();
    let results: Vec<(u64, Vec<u64>)> = std::thread::scope(|scope| {
        let handles: Vec<_> = lens
            .chunks(chunk)
            .map(|part| {
                scope.spawn(move || {
                    let mut bytes = 0u64;
                    let mut samples = Vec::with_capacity(part.len());
                    for &len in part {
                        let t = Instant::now();
                        {
                            let mut buf = vec![0u8; len];
                            let mut i = 0;
                            while i < len {
                                buf[i] = 1;
                                i += PAGE;
                            }
                            std::hint::black_box(&buf[..1.min(len)]);
                        }
                        samples.push(t.elapsed().as_micros() as u64);
                        bytes += len as u64;
                    }
                    (bytes, samples)
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    st.wall = start.elapsed();
    for (bytes, samples) in results {
        st.n += samples.len();
        st.bytes += bytes;
        st.samples.extend(samples);
    }
    st
}

/// A buffer as large as the largest of `files`, allocated and touched up front,
/// for the reused-buffer phases.
fn reuse_buffer(files: &[PathBuf]) -> Vec<u8> {
    let max = files.iter().filter_map(|p| p.metadata().ok()).map(|m| m.len() as usize).max().unwrap_or(0);
    vec![1u8; max]
}

/// Open, stat and read one whole file into `buf`, which is large enough.
fn read_into(p: &Path, buf: &mut [u8]) -> Option<usize> {
    let f = File::open(p).ok()?;
    let len = f.metadata().ok()?.len() as usize;
    read_exact_at(&f, &mut buf[..len], 0).ok()?;
    std::hint::black_box(&buf[..1.min(len)]);
    Some(len)
}

/// P3r: P3 reading every file into one buffer allocated before the timers
/// start. P3 minus P3r is what the per-read allocation costs in the read path
/// itself, and is what buffer reuse in the gateway could save.
fn p3r_reuse(files: &[PathBuf]) -> Stats {
    let mut st = Stats::new("P3r gateway, reused buf");
    let mut buf = reuse_buffer(files);
    let start = Instant::now();
    for p in files {
        let t = Instant::now();
        if let Some(len) = read_into(p, &mut buf) {
            st.bytes += len as u64;
            st.n += 1;
        }
        st.samples.push(t.elapsed().as_micros() as u64);
    }
    st.wall = start.elapsed();
    st
}

/// P7r: P7 with one reused buffer per thread. Its scaling over P3r, against
/// P7's over P3, splits P7's serialisation between the allocator and the file
/// path: if P7r scales where P7 does not, threads were waiting on allocation.
fn p7r_parallel_reuse(files: &[PathBuf], threads: usize) -> Stats {
    let mut st = Stats::new("P7r parallel, reused buf");
    let chunk = files.len().div_ceil(threads.max(1)).max(1);
    let start = Instant::now();
    let results: Vec<(usize, u64, Vec<u64>)> = std::thread::scope(|scope| {
        let handles: Vec<_> = files
            .chunks(chunk)
            .map(|part| {
                scope.spawn(move || {
                    let mut buf = reuse_buffer(part);
                    let mut n = 0usize;
                    let mut bytes = 0u64;
                    let mut samples = Vec::with_capacity(part.len());
                    for p in part {
                        let t = Instant::now();
                        if let Some(len) = read_into(p, &mut buf) {
                            bytes += len as u64;
                            n += 1;
                        }
                        samples.push(t.elapsed().as_micros() as u64);
                    }
                    (n, bytes, samples)
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    st.wall = start.elapsed();
    for (n, bytes, samples) in results {
        st.n += n;
        st.bytes += bytes;
        st.samples.extend(samples);
    }
    st
}

fn mib_per_s(s: &Stats) -> f64 {
    (s.bytes as f64 / MIB as f64) / s.wall.as_secs_f64().max(f64::MIN_POSITIVE)
}

// ---------------------------------------------------------------- main

struct Args {
    dir: PathBuf,
    limit: usize,
    threads: usize,
    reps: usize,
    gen_count: Option<usize>,
    gen_size: usize,
    keep_concat: bool,
    no_concat: bool,
}

const USAGE: &str = "\
readbench --dir <archive dir> [--limit N] [--threads T] [--reps R]
          [--generate N --size BYTES] [--no-concat] [--keep-concat]

Splits the archive's per-instance file read into open / stat / read phases so a
platform gap can be attributed to per-open cost (AV minifilter, filter stack) or
to per-byte throughput.

  --dir PATH      corpus to read; a real dicom-archive, or the --generate target
  --limit N       stop after N files (default 2000)
  --threads T     threads for P7 (default: available parallelism)
  --reps R        re-reads per file in P5 (default 3)
  --generate N    first write N synthetic .dcm files into --dir
  --size BYTES    size of each generated file (default 524288)
  --no-concat     skip P6, which needs free space equal to the corpus
  --keep-concat   leave the P6 file behind instead of deleting it";

fn parse_args() -> Result<Args, String> {
    let mut a = Args {
        dir: PathBuf::from("."),
        limit: 2000,
        threads: std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4),
        reps: 3,
        gen_count: None,
        gen_size: 512 * KIB,
        keep_concat: false,
        no_concat: false,
    };
    let mut it = std::env::args().skip(1);
    let mut saw_dir = false;
    while let Some(arg) = it.next() {
        let mut val = |name: &str| -> Result<String, String> {
            it.next().ok_or_else(|| format!("{name} needs a value"))
        };
        match arg.as_str() {
            "--dir" => {
                a.dir = PathBuf::from(val("--dir")?);
                saw_dir = true;
            }
            "--limit" => a.limit = val("--limit")?.parse().map_err(|e| format!("--limit: {e}"))?,
            "--threads" => a.threads = val("--threads")?.parse().map_err(|e| format!("--threads: {e}"))?,
            "--reps" => a.reps = val("--reps")?.parse().map_err(|e| format!("--reps: {e}"))?,
            "--generate" => a.gen_count = Some(val("--generate")?.parse().map_err(|e| format!("--generate: {e}"))?),
            "--size" => a.gen_size = val("--size")?.parse().map_err(|e| format!("--size: {e}"))?,
            "--keep-concat" => a.keep_concat = true,
            "--no-concat" => a.no_concat = true,
            "-h" | "--help" => {
                println!("{USAGE}");
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    if !saw_dir && a.gen_count.is_none() {
        return Err("need --dir <archive dir>, or --generate N to make a corpus".into());
    }
    Ok(a)
}

fn main() {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("readbench: {e}\nreadbench --help for usage");
            std::process::exit(2);
        }
    };

    if let Some(count) = args.gen_count {
        println!("generating {count} files of {} KiB in {} ...", args.gen_size / KIB, args.dir.display());
        if let Err(e) = generate(&args.dir, count, args.gen_size) {
            eprintln!("readbench: generate failed: {e}");
            std::process::exit(1);
        }
    }

    let mut files = Vec::new();
    if let Err(e) = collect_files(&args.dir, &mut files, args.limit) {
        eprintln!("readbench: cannot walk {}: {e}", args.dir.display());
        std::process::exit(1);
    }
    files.sort();
    if files.is_empty() {
        eprintln!("readbench: no files under {}", args.dir.display());
        std::process::exit(1);
    }

    let total: u64 = files.iter().filter_map(|p| p.metadata().ok()).map(|m| m.len()).sum();
    println!(
        "os={} dir={} files={} total={:.1} MiB mean_file={:.0} KiB threads={} reps={}",
        std::env::consts::OS,
        args.dir.display(),
        files.len(),
        total as f64 / MIB as f64,
        (total as f64 / files.len() as f64) / KIB as f64,
        args.threads,
        args.reps,
    );
    println!();
    println!("{}", header());

    // Warm pass, not reported: the question is steady-state cost, and the first
    // touch of a corpus carries the page-cache fill on both platforms.
    let _ = p3_gateway(&files);

    let mut rows: Vec<String> = Vec::new();
    rows.push(p1_open_only(&files).row());
    rows.push(p2_open_stat(&files).row());
    let p3 = p3_gateway(&files);
    rows.push(p3.row());

    let sp = p4_split(&files);
    for s in [&sp.open, &sp.stat, &sp.head, &sp.tail] {
        rows.push(s.row());
    }

    let p5 = p5_reread(&files, args.reps);
    rows.push(p5.row());

    let mut concat_mbs = None;
    if !args.no_concat {
        let concat = args.dir.join("_readbench_concat.bin");
        match build_concat(&files, &concat).and_then(|_| p6_concat(&concat)) {
            Ok(s) => {
                concat_mbs = Some((s.bytes as f64 / MIB as f64) / s.wall.as_secs_f64().max(f64::MIN_POSITIVE));
                rows.push(s.row());
            }
            Err(e) => eprintln!("readbench: concat phase skipped: {e}"),
        }
        if !args.keep_concat {
            let _ = std::fs::remove_file(&concat);
        }
    }

    let p7 = p7_parallel(&files, args.threads);
    let p7_wall = p7.wall.as_secs_f64();
    let p3_wall = p3.wall.as_secs_f64();
    rows.push(p7.row());

    let p8 = p8_alloc_touch(&files);
    rows.push(p8.row());

    let (p9, p9b) = p9_memcpy(total as usize, args.threads);
    rows.push(p9.row());
    rows.push(p9b.row());

    // Allocator controls, run last so the phases above stay comparable with
    // runs made before these existed.
    let p8b = p8b_alloc_touch_parallel(&files, args.threads);
    rows.push(p8b.row());
    let p3r = p3r_reuse(&files);
    rows.push(p3r.row());
    let p7r = p7r_parallel_reuse(&files, args.threads);
    rows.push(p7r.row());

    for r in rows {
        println!("{r}");
    }

    // ------------------------------------------------------------ verdict
    let (p3_mean, p5_mean) = (p3.mean(), p5.mean());
    println!();
    println!("interpretation");
    let open_share = if p3_mean > 0 { 100.0 * sp.open.mean() as f64 / p3_mean as f64 } else { 0.0 };
    let head_share = if p3_mean > 0 { 100.0 * sp.head.mean() as f64 / p3_mean as f64 } else { 0.0 };
    println!("  open is {open_share:.0}% of a gateway read; first read is {head_share:.0}%");
    println!(
        "  same bytes without an open: {p5_mean} us vs {p3_mean} us with one ({:.1}x)",
        p3_mean as f64 / p5_mean.max(1) as f64
    );
    if let Some(mbs) = concat_mbs {
        let per_file = (p3.bytes as f64 / MIB as f64) / p3_wall.max(f64::MIN_POSITIVE);
        println!("  {mbs:.0} MiB/s from one file vs {per_file:.0} MiB/s file-by-file ({:.1}x)", mbs / per_file.max(0.001));
    }
    println!(
        "  alloc + page faults alone: {} us of the {p3_mean} us gateway read ({:.0}%)",
        p8.mean(),
        if p3_mean > 0 { 100.0 * p8.mean() as f64 / p3_mean as f64 } else { 0.0 }
    );
    println!(
        "  {} threads gave {:.1}x the single-threaded file rate",
        args.threads,
        p3_wall / p7_wall.max(f64::MIN_POSITIVE)
    );
    if let Some(mbs) = concat_mbs {
        println!(
            "  page cache -> user, one handle: {mbs:.0} MiB/s vs bare memcpy {:.0} MiB/s ({:.0}% of memory speed)",
            mib_per_s(&p9),
            100.0 * mbs / mib_per_s(&p9).max(0.001)
        );
    }
    println!(
        "  {} threads: files {:.0} MiB/s vs bare memcpy {:.0} MiB/s ({:.0}% of memory speed)",
        args.threads,
        mib_per_s(&p7),
        mib_per_s(&p9b),
        100.0 * mib_per_s(&p7) / mib_per_s(&p9b).max(0.001)
    );
    let scaling = |single: &Stats, par: &Stats| single.wall.as_secs_f64() / par.wall.as_secs_f64().max(f64::MIN_POSITIVE);
    println!(
        "  alloc+touch, {} threads: {:.1}x the single-threaded rate",
        args.threads,
        scaling(&p8, &p8b)
    );
    println!(
        "  reused buffer: {} us vs {p3_mean} us per read ({:.0}% saved)",
        p3r.mean(),
        if p3_mean > 0 { 100.0 * (p3_mean as f64 - p3r.mean() as f64) / p3_mean as f64 } else { 0.0 }
    );
    println!(
        "  {} threads over one: {:.1}x with a fresh buffer per read, {:.1}x with a reused one",
        args.threads,
        scaling(&p3, &p7),
        scaling(&p3r, &p7r)
    );
    println!();
    println!("  per-open cost    -> P1/P4a large next to P4c/P4d");
    println!("  per-byte cost    -> P6 well below P9: the read path, not memory, limits throughput");
    println!("  serialisation    -> P7 well below P9b: threads wait on each other, not on memory");
    println!("  allocator        -> P7r scales where P7 does not, and P8b barely scales: the wait is allocation");
}
