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
//! Instance payloads: dataset bytes held in memory, or a region of an open
//! file that is read piece by piece while it is sent.
//!
//! A multi-hundred-megabyte RT Dose served from the archive then never has to
//! fit in memory, and its first bytes go out as soon as the file is open.

use std::fs::File;
use std::io;
use std::sync::Arc;

use bytes::Bytes;
use futures_util::Stream;

use crate::perf::BackendPhases;

/// Size of each read from a file payload when it is streamed.
pub const FILE_CHUNK: usize = 1 << 20;

/// The bare dataset of an instance.
#[derive(Clone)]
pub enum Payload {
    /// Reference-counted bytes; clones share the buffer.
    Memory(Bytes),
    /// A region of an open file, read as it is sent.
    File(FileSlice),
}

impl Default for Payload {
    fn default() -> Self {
        Payload::Memory(Bytes::new())
    }
}

impl From<Bytes> for Payload {
    fn from(bytes: Bytes) -> Self {
        Payload::Memory(bytes)
    }
}

impl From<Vec<u8>> for Payload {
    fn from(bytes: Vec<u8>) -> Self {
        Payload::Memory(bytes.into())
    }
}

impl Payload {
    /// Time the reads of a file payload against `phases`: as file work and
    /// backend time of the operation that retrieved it, wherever the reads
    /// happen. An in-memory payload is returned unchanged.
    pub fn timed_by(self, phases: BackendPhases) -> Self {
        match self {
            Payload::File(file) => Payload::File(FileSlice { phases, ..file }),
            memory => memory,
        }
    }

    /// Dataset length in bytes.
    pub fn len(&self) -> u64 {
        match self {
            Payload::Memory(bytes) => bytes.len() as u64,
            Payload::File(file) => file.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The whole dataset in memory, for the paths that must decode, re-encode
    /// or buffer an instance. A file payload is read completely — this
    /// **blocks** on file I/O.
    pub fn bytes(&self) -> io::Result<Bytes> {
        match self {
            Payload::Memory(bytes) => Ok(bytes.clone()),
            Payload::File(file) => file.read(0, file.len() as usize),
        }
    }

    /// Up to `max` leading bytes, to peek at the start of the dataset.
    /// Blocks on file I/O for a file payload.
    pub fn head(&self, max: usize) -> io::Result<Bytes> {
        match self {
            Payload::Memory(bytes) => Ok(bytes.slice(..bytes.len().min(max))),
            Payload::File(file) => file.read(0, max),
        }
    }

    /// The dataset as a stream of chunks, for sending from async code. File
    /// reads run on the blocking pool, [`FILE_CHUNK`] bytes at a time; a read
    /// error ends the stream after it is yielded.
    pub fn stream(&self) -> impl Stream<Item = io::Result<Bytes>> + Send + use<> {
        let payload = self.clone();
        futures_util::stream::unfold(Some(0u64), move |pos| {
            let payload = payload.clone();
            async move {
                let pos = pos?;
                match payload {
                    Payload::Memory(bytes) => {
                        (pos == 0 && !bytes.is_empty()).then(|| (Ok(bytes), None))
                    }
                    Payload::File(file) => {
                        if pos >= file.len() {
                            return None;
                        }
                        let read = tokio::task::spawn_blocking(move || file.read(pos, FILE_CHUNK)).await;
                        Some(match read {
                            Ok(Ok(chunk)) => {
                                let next = pos + chunk.len() as u64;
                                (Ok(chunk), Some(next))
                            }
                            Ok(Err(e)) => (Err(e), None),
                            Err(e) => (Err(io::Error::other(e)), None),
                        })
                    }
                }
            }
        })
    }
}

/// A byte range of an open file.
///
/// Reads are positional, so clones can read concurrently, and the open handle
/// keeps a file that is deleted meanwhile readable. A file rewritten shorter
/// in place fails the read instead of yielding a truncated instance.
#[derive(Clone)]
pub struct FileSlice {
    file: Arc<File>,
    offset: u64,
    len: u64,
    /// Where reads are timed; untimed until [`Payload::timed_by`].
    phases: BackendPhases,
}

impl FileSlice {
    pub fn new(file: File, offset: u64, len: u64) -> Self {
        Self { file: Arc::new(file), offset, len, phases: BackendPhases::default() }
    }

    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The part of this slice from `from` bytes in, sharing the open file.
    pub fn tail(&self, from: u64) -> FileSlice {
        let from = from.min(self.len);
        Self {
            file: Arc::clone(&self.file),
            offset: self.offset + from,
            len: self.len - from,
            phases: self.phases.clone(),
        }
    }

    /// `len` bytes from `from` bytes in (both clamped to this slice), sharing
    /// the open file.
    pub fn slice(&self, from: u64, len: u64) -> FileSlice {
        let tail = self.tail(from);
        FileSlice { len: tail.len.min(len), ..tail }
    }

    /// Up to `max` bytes starting `pos` bytes into the slice (fewer only at its end).
    pub fn read(&self, pos: u64, max: usize) -> io::Result<Bytes> {
        self.read_vec(pos, max).map(Bytes::from)
    }

    /// [`read`](Self::read) into a fresh `Vec`, for callers that need one.
    pub fn read_vec(&self, pos: u64, max: usize) -> io::Result<Vec<u8>> {
        let len = (self.len.saturating_sub(pos)).min(max as u64) as usize;
        let mut buf = vec![0u8; len];
        self.phases.streamed_read(|| read_exact_at(&self.file, &mut buf, self.offset + pos)).map_err(|e| {
            if e.kind() == io::ErrorKind::UnexpectedEof {
                io::Error::new(e.kind(), "archive file is shorter than when it was opened")
            } else {
                e
            }
        })?;
        Ok(buf)
    }
}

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

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;
    use std::io::Write;

    /// A file holding `header` followed by `data`, as a payload over `data`.
    fn file_payload(header: &[u8], data: &[u8]) -> (Payload, tempfile::NamedTempFile) {
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(header).unwrap();
        tmp.write_all(data).unwrap();
        let file = File::open(tmp.path()).unwrap();
        (Payload::File(FileSlice::new(file, header.len() as u64, data.len() as u64)), tmp)
    }

    fn data(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i % 251) as u8).collect()
    }

    #[test]
    fn a_file_payload_reads_exactly_its_region() {
        let body = data(3000);
        let (payload, _tmp) = file_payload(b"HEADER", &body);
        assert_eq!(payload.len(), 3000);
        assert_eq!(&payload.bytes().unwrap()[..], &body[..]);
        assert_eq!(&payload.head(10).unwrap()[..], &body[..10]);
        let Payload::File(file) = &payload else { unreachable!() };
        assert_eq!(&file.read(2990, 100).unwrap()[..], &body[2990..], "a read stops at the end of the slice");
    }

    #[tokio::test]
    async fn a_file_payload_streams_in_chunks_that_add_up() {
        let body = data(2 * FILE_CHUNK + 123);
        let (payload, _tmp) = file_payload(b"PREAMBLE", &body);
        let chunks: Vec<Bytes> = payload.stream().map(|c| c.unwrap()).collect().await;
        assert_eq!(chunks.len(), 3);
        assert!(chunks.iter().all(|c| c.len() <= FILE_CHUNK));
        assert_eq!(chunks.concat(), body);
    }

    #[tokio::test]
    async fn a_memory_payload_streams_as_one_chunk_or_none() {
        let chunks: Vec<_> = Payload::from(vec![1u8, 2, 3]).stream().collect().await;
        assert_eq!(chunks.len(), 1);
        assert_eq!(Payload::default().stream().count().await, 0);
    }

    #[test]
    fn a_file_shortened_after_opening_is_an_error_not_a_truncated_instance() {
        let body = data(5000);
        let (payload, tmp) = file_payload(b"", &body);
        std::fs::OpenOptions::new().write(true).open(tmp.path()).unwrap().set_len(1000).unwrap();
        let err = payload.bytes().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof, "{err}");
    }
}
