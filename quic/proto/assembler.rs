//! Bounded ordered stream reassembly.
//!
//! The assembler keeps a sorted deque of [`Bytes`] chunks and an in-order fast
//! path. A hard chunk cap is checked on every insert, independently of byte
//! accounting, so small gapped frames cannot multiply metadata without bound.

use alloc::collections::VecDeque;

use bytes::{Buf, Bytes, BytesMut};

use crate::proto::varint::MAX;

/// The maximum stream offset permitted by QUIC.
pub const MAX_STREAM_OFFSET: u64 = MAX;

/// A received chunk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chunk {
    /// Offset in the stream.
    pub offset: u64,
    /// Data.
    pub bytes: Bytes,
}

/// A reassembly failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssemblerError {
    /// The offset plus length exceeds the QUIC maximum.
    OffsetOverflow,
    /// The number of buffered chunks exceeded the hard cap.
    TooManyChunks,
    /// The buffered byte count exceeded the stream window.
    BufferLimit,
}

/// A bounded ordered reassembler.
#[derive(Debug)]
pub struct Assembler {
    chunks: VecDeque<Chunk>,
    read_offset: u64,
    end: u64,
    buffered: usize,
    max_chunks: usize,
    max_buffer: usize,
}

impl Default for Assembler {
    fn default() -> Self {
        Self::new(256, 128 * 1024)
    }
}

impl Assembler {
    /// Creates an assembler with explicit caps.
    pub fn new(max_chunks: usize, max_buffer: usize) -> Self {
        Self {
            chunks: VecDeque::new(),
            read_offset: 0,
            end: 0,
            buffered: 0,
            max_chunks: max_chunks.max(1),
            max_buffer: max_buffer.max(1),
        }
    }

    /// Returns the next byte offset the application will read.
    pub fn read_offset(&self) -> u64 {
        self.read_offset
    }

    /// Returns the highest offset received, including the FIN offset.
    pub fn end(&self) -> u64 {
        self.end
    }

    /// Returns the number of buffered bytes.
    pub fn buffered(&self) -> usize {
        self.buffered
    }

    /// Returns the number of buffered chunks.
    pub fn chunk_count(&self) -> usize {
        self.chunks.len()
    }

    /// Returns whether a chunk at the current read offset is available.
    pub fn has_readable(&self) -> bool {
        self.chunks.front().is_some_and(|chunk| {
            chunk.offset <= self.read_offset && chunk.offset + chunk.bytes.len() as u64 > self.read_offset
        })
    }

    /// Inserts data. Empty STREAM payloads (including a FIN-only frame) are
    /// accepted and do not create a chunk.
    pub fn insert(&mut self, offset: u64, bytes: Bytes) -> Result<(), AssemblerError> {
        let len = bytes.len() as u64;
        let end = offset.checked_add(len).ok_or(AssemblerError::OffsetOverflow)?;
        if end > MAX_STREAM_OFFSET {
            return Err(AssemblerError::OffsetOverflow);
        }
        self.end = self.end.max(end);
        if bytes.is_empty() {
            return Ok(());
        }
        if end <= self.read_offset {
            return Ok(());
        }

        let mut offset = offset;
        let mut bytes = bytes;
        if offset < self.read_offset {
            let skip = (self.read_offset - offset) as usize;
            bytes.advance(skip);
            offset = self.read_offset;
        }

        // Trim against the previous chunk when possible, then remove or trim
        // any chunks covered by the new data. Chunks are kept sorted.
        let idx = self.chunks.partition_point(|chunk| chunk.offset < offset);
        if let Some(previous) = idx.checked_sub(1).and_then(|i| self.chunks.get_mut(i)) {
            let previous_end = previous.offset.saturating_add(previous.bytes.len() as u64);
            if previous_end > offset {
                let skip = (previous_end - offset) as usize;
                if skip >= bytes.len() {
                    return Ok(());
                }
                bytes.advance(skip);
                offset = previous_end;
            }
        }

        let new_end = offset + bytes.len() as u64;
        let mut remove_end = idx;
        while let Some(chunk) = self.chunks.get(remove_end) {
            if chunk.offset >= new_end {
                break;
            }
            remove_end += 1;
        }
        for _ in idx..remove_end {
            let chunk = self.chunks.remove(idx).expect("index checked above");
            self.buffered = self.buffered.saturating_sub(chunk.bytes.len());
        }
        // A chunk after the insertion point may overlap the tail of the new
        // data. Trim it instead of dropping the part that extends beyond.
        if let Some(next) = self.chunks.get_mut(idx)
            && next.offset < new_end
        {
            let skip = (new_end - next.offset) as usize;
            if skip >= next.bytes.len() {
                let chunk = self.chunks.remove(idx).expect("index checked above");
                self.buffered = self.buffered.saturating_sub(chunk.bytes.len());
            } else {
                next.bytes.advance(skip);
                next.offset = new_end;
                self.buffered = self.buffered.saturating_sub(skip);
            }
        }

        self.chunks.insert(
            idx,
            Chunk {
                offset,
                bytes,
            },
        );
        self.buffered = self.buffered.saturating_add(self.chunks[idx].bytes.len());

        if self.buffered > self.max_buffer || self.chunks.len() > self.max_chunks {
            self.compact();
            if self.chunks.len() > self.max_chunks {
                while self.chunks.len() > self.max_chunks {
                    if let Some(chunk) = self.chunks.pop_front() {
                        self.buffered = self.buffered.saturating_sub(chunk.bytes.len());
                    }
                }
                return Err(AssemblerError::TooManyChunks);
            }
            if self.buffered > self.max_buffer {
                return Err(AssemblerError::BufferLimit);
            }
        }
        Ok(())
    }

    /// Returns the next chunk, up to `max` bytes.
    ///
    /// Ordered reads only return data at the current read offset. Data that is
    /// still gapped remains buffered.
    pub fn read(&mut self, max: usize) -> Option<Chunk> {
        if max == 0 {
            return None;
        }
        loop {
            let chunk = self.chunks.front_mut()?;
            if chunk.offset > self.read_offset {
                return None;
            }
            let end = chunk.offset + chunk.bytes.len() as u64;
            if end <= self.read_offset {
                let chunk = self.chunks.pop_front().expect("front checked above");
                self.buffered = self.buffered.saturating_sub(chunk.bytes.len());
                continue;
            }
            let skip = (self.read_offset - chunk.offset) as usize;
            if skip > 0 {
                chunk.bytes.advance(skip);
                chunk.offset = self.read_offset;
                self.buffered = self.buffered.saturating_sub(skip);
            }
            let take = max.min(chunk.bytes.len());
            let offset = chunk.offset;
            let bytes = if take < chunk.bytes.len() {
                let bytes = chunk.bytes.split_to(take);
                chunk.offset += take as u64;
                self.buffered = self.buffered.saturating_sub(take);
                bytes
            } else {
                let chunk = self.chunks.pop_front().expect("front checked above");
                self.buffered = self.buffered.saturating_sub(chunk.bytes.len());
                chunk.bytes
            };
            self.read_offset += bytes.len() as u64;
            return Some(Chunk {
                offset,
                bytes,
            });
        }
    }

    /// Discards all buffered data and advances the read offset to the current
    /// end.
    pub fn clear(&mut self) {
        self.read_offset = self.end;
        self.chunks.clear();
        self.buffered = 0;
    }

    /// Resets the assembler to its initial state.
    pub fn reset(&mut self) {
        self.read_offset = 0;
        self.end = 0;
        self.chunks.clear();
        self.buffered = 0;
    }

    fn compact(&mut self) {
        if self.chunks.len() <= 1 {
            return;
        }
        let old = core::mem::take(&mut self.chunks);
        let mut rebuilt: VecDeque<Chunk> = VecDeque::with_capacity(old.len());
        let mut current: Option<(u64, BytesMut)> = None;
        for chunk in old {
            if chunk.bytes.is_empty() {
                continue;
            }
            match current.take() {
                Some((start, mut buffer)) if start + buffer.len() as u64 == chunk.offset => {
                    buffer.extend_from_slice(&chunk.bytes);
                    current = Some((start, buffer));
                }
                Some((start, buffer)) => {
                    rebuilt.push_back(Chunk {
                        offset: start,
                        bytes: buffer.freeze(),
                    });
                    current = Some((chunk.offset, BytesMut::from(&chunk.bytes[..])));
                }
                None => {
                    current = Some((chunk.offset, BytesMut::from(&chunk.bytes[..])));
                }
            }
        }
        if let Some((start, buffer)) = current {
            rebuilt.push_back(Chunk {
                offset: start,
                bytes: buffer.freeze(),
            });
        }
        self.chunks = rebuilt;
        self.buffered = self.chunks.iter().map(|chunk| chunk.bytes.len()).sum();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn in_order_reads() {
        let mut assembler = Assembler::new(4, 1024);
        assembler.insert(0, Bytes::from_static(b"hello ")).unwrap();
        assembler.insert(6, Bytes::from_static(b"world")).unwrap();
        let mut out = Vec::new();
        while let Some(chunk) = assembler.read(3) {
            out.extend_from_slice(&chunk.bytes);
        }
        assert_eq!(out, b"hello world");
        assert_eq!(assembler.read_offset(), 11);
    }

    #[test]
    fn gapped_data_is_buffered() {
        let mut assembler = Assembler::new(4, 1024);
        assembler.insert(5, Bytes::from_static(b"world")).unwrap();
        assert!(assembler.read(10).is_none());
        assembler.insert(0, Bytes::from_static(b"hello")).unwrap();
        let chunk = assembler.read(10).unwrap();
        assert_eq!(&chunk.bytes[..], b"hello");
    }

    #[test]
    fn empty_frames_are_ignored() {
        let mut assembler = Assembler::new(4, 1024);
        assembler.insert(0, Bytes::new()).unwrap();
        assert_eq!(assembler.chunk_count(), 0);
        assert_eq!(assembler.read_offset(), 0);
    }

    #[test]
    fn chunk_cap_bounds_metadata() {
        let mut assembler = Assembler::new(4, 1024 * 1024);
        let mut error = false;
        for index in 0..10 {
            let offset = index * 3;
            if assembler.insert(offset, Bytes::from_static(b"x")).is_err() {
                error = true;
                break;
            }
        }
        assert!(error);
        assert!(assembler.chunk_count() <= 4);
    }

    #[test]
    fn offset_overflow_is_rejected() {
        let mut assembler = Assembler::new(4, 1024);
        assert_eq!(
            assembler.insert(MAX_STREAM_OFFSET, Bytes::from_static(b"x")),
            Err(AssemblerError::OffsetOverflow)
        );
    }

    #[test]
    fn overlapping_data_is_not_duplicated() {
        let mut assembler = Assembler::new(8, 1024);
        assembler.insert(0, Bytes::from_static(b"abcdef")).unwrap();
        assembler.insert(2, Bytes::from_static(b"cdefgh")).unwrap();
        let mut out = Vec::new();
        while let Some(chunk) = assembler.read(16) {
            out.extend_from_slice(&chunk.bytes);
        }
        assert_eq!(out, b"abcdefgh");
    }
}
