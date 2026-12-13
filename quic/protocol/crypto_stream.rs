//! Bounded CRYPTO stream reassembly.

use alloc::collections::VecDeque;

use bytes::{Buf, Bytes, BytesMut};

use crate::protocol::varint::MAX;

/// A CRYPTO reassembly failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CryptoBufferError {
    /// The offset or length exceeds the QUIC maximum.
    OffsetOverflow,
    /// The out-of-order buffer exceeded its configured bound.
    TooLarge,
}

/// The default maximum number of buffered CRYPTO chunks.
///
/// A peer can otherwise send one small out-of-order CRYPTO frame per packet and
/// make metadata, sorting cost and allocation grow without bound even though
/// the byte limit is respected.
pub const DEFAULT_MAX_CHUNKS: usize = 256;

/// A bounded CRYPTO stream for one packet-number space.
#[derive(Debug)]
pub struct CryptoStream {
    chunks: VecDeque<(u64, Bytes)>,
    read_offset: u64,
    buffered: usize,
    max_buffer: usize,
    max_chunks: usize,
}

impl CryptoStream {
    /// Creates a stream with a byte bound and the default chunk bound.
    pub fn new(max_buffer: usize) -> Self {
        Self::with_chunks(max_buffer, DEFAULT_MAX_CHUNKS)
    }

    /// Creates a stream with explicit byte and chunk bounds.
    pub fn with_chunks(max_buffer: usize, max_chunks: usize) -> Self {
        Self {
            chunks: VecDeque::new(),
            read_offset: 0,
            buffered: 0,
            max_buffer: max_buffer.max(1),
            max_chunks: max_chunks.max(1),
        }
    }

    /// Returns the next offset expected by TLS.
    pub fn read_offset(&self) -> u64 {
        self.read_offset
    }

    /// Returns the number of buffered bytes.
    pub fn buffered(&self) -> usize {
        self.buffered
    }

    /// Returns the number of buffered chunks.
    pub fn chunk_count(&self) -> usize {
        self.chunks.len()
    }

    /// Inserts CRYPTO data.
    pub fn insert(&mut self, offset: u64, data: Bytes) -> Result<(), CryptoBufferError> {
        let end = offset
            .checked_add(data.len() as u64)
            .ok_or(CryptoBufferError::OffsetOverflow)?;
        if end > MAX {
            return Err(CryptoBufferError::OffsetOverflow);
        }
        if data.is_empty() || end <= self.read_offset {
            return Ok(());
        }
        if offset.saturating_sub(self.read_offset) > self.max_buffer as u64 {
            return Err(CryptoBufferError::TooLarge);
        }
        let mut offset = offset;
        let mut data = data;
        if offset < self.read_offset {
            let skip = (self.read_offset - offset) as usize;
            data.advance(skip);
            offset = self.read_offset;
        }

        // Drop duplicate and overlapping data. The CRYPTO stream is in order,
        // so keeping the first copy is correct.
        let idx = self.chunks.partition_point(|(chunk_offset, _)| *chunk_offset < offset);
        if let Some((previous_offset, previous)) = idx.checked_sub(1).and_then(|i| self.chunks.get_mut(i)) {
            let previous_end = previous_offset.saturating_add(previous.len() as u64);
            if previous_end > offset {
                let skip = (previous_end - offset) as usize;
                if skip >= data.len() {
                    return Ok(());
                }
                data.advance(skip);
                offset = previous_end;
            }
        }

        let new_end = offset + data.len() as u64;
        // Remove fully covered chunks and preserve the tail of a chunk that
        // straddles `new_end`. Dropping the tail loses bytes that the peer has
        // already sent and will not retransmit.
        let index = idx;
        let mut trim = None;
        while let Some((chunk_offset, chunk)) = self.chunks.get(index) {
            let start = *chunk_offset;
            if start >= new_end {
                break;
            }
            let chunk_end = start.saturating_add(chunk.len() as u64);
            if chunk_end <= new_end {
                let chunk_len = chunk.len();
                let (_, chunk) = self.chunks.remove(index).expect("index checked above");
                debug_assert_eq!(chunk.len(), chunk_len);
                self.buffered = self.buffered.saturating_sub(chunk_len);
            } else {
                trim = Some((new_end - start) as usize);
                break;
            }
        }
        if let Some(skip) = trim {
            let (chunk_offset, chunk) = self.chunks.get_mut(index).expect("index checked above");
            chunk.advance(skip);
            *chunk_offset = new_end;
            self.buffered = self.buffered.saturating_sub(skip);
        }

        self.chunks.insert(idx, (offset, data));
        self.buffered = self.buffered.saturating_add(self.chunks[idx].1.len());

        if self.buffered > self.max_buffer || self.chunks.len() > self.max_chunks {
            self.compact();
            if self.chunks.len() > self.max_chunks {
                while self.chunks.len() > self.max_chunks {
                    if let Some((_, chunk)) = self.chunks.pop_front() {
                        self.buffered = self.buffered.saturating_sub(chunk.len());
                    }
                }
                return Err(CryptoBufferError::TooLarge);
            }
            if self.buffered > self.max_buffer {
                return Err(CryptoBufferError::TooLarge);
            }
        }
        Ok(())
    }

    /// Takes the next contiguous chunk, advancing the read offset.
    pub fn take_contiguous(&mut self) -> Option<Bytes> {
        loop {
            let (offset, data) = self.chunks.front_mut()?;
            if *offset > self.read_offset {
                return None;
            }
            let skip = (self.read_offset - *offset) as usize;
            let total_len = data.len();
            if skip >= total_len {
                let (_, data) = self.chunks.pop_front()?;
                self.buffered = self.buffered.saturating_sub(data.len());
                continue;
            }
            let mut data = self.chunks.pop_front()?.1;
            self.buffered = self.buffered.saturating_sub(total_len);
            if skip > 0 {
                data.advance(skip);
            }
            self.read_offset = self.read_offset.saturating_add(data.len() as u64);
            return Some(data);
        }
    }

    /// Discards all buffered data.
    pub fn clear(&mut self) {
        self.chunks.clear();
        self.buffered = 0;
    }

    /// Resets the stream to offset zero.
    pub fn reset(&mut self) {
        self.clear();
        self.read_offset = 0;
    }

    /// Merges adjacent chunks to reclaim metadata and keep the chunk count
    /// bounded without dropping data.
    fn compact(&mut self) {
        if self.chunks.len() <= 1 {
            return;
        }
        let old = core::mem::take(&mut self.chunks);
        let mut rebuilt: VecDeque<(u64, Bytes)> = VecDeque::with_capacity(old.len());
        let mut current: Option<(u64, BytesMut)> = None;
        for (offset, bytes) in old {
            if bytes.is_empty() {
                continue;
            }
            match current.take() {
                Some((start, mut buffer)) if start + buffer.len() as u64 == offset => {
                    buffer.extend_from_slice(&bytes);
                    current = Some((start, buffer));
                }
                Some((start, buffer)) => {
                    rebuilt.push_back((start, buffer.freeze()));
                    current = Some((offset, BytesMut::from(&bytes[..])));
                }
                None => current = Some((offset, BytesMut::from(&bytes[..]))),
            }
        }
        if let Some((start, buffer)) = current {
            rebuilt.push_back((start, buffer.freeze()));
        }
        self.chunks = rebuilt;
        self.buffered = self.chunks.iter().map(|(_, data)| data.len()).sum();
    }
}

impl Default for CryptoStream {
    fn default() -> Self {
        Self::new(512 * 1024)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn in_order_data_is_returned() {
        let mut crypto = CryptoStream::new(1024);
        crypto.insert(0, Bytes::from_static(b"hello")).unwrap();
        assert_eq!(&crypto.take_contiguous().unwrap()[..], b"hello");
        assert!(crypto.take_contiguous().is_none());
    }

    #[test]
    fn out_of_order_is_buffered() {
        let mut crypto = CryptoStream::new(1024);
        crypto.insert(5, Bytes::from_static(b"world")).unwrap();
        assert!(crypto.take_contiguous().is_none());
        crypto.insert(0, Bytes::from_static(b"hello")).unwrap();
        assert_eq!(&crypto.take_contiguous().unwrap()[..], b"hello");
        assert_eq!(&crypto.take_contiguous().unwrap()[..], b"world");
    }

    #[test]
    fn high_offsets_do_not_allocate() {
        let mut crypto = CryptoStream::new(1024);
        assert_eq!(
            crypto.insert(1 << 40, Bytes::from_static(b"x")),
            Err(CryptoBufferError::TooLarge)
        );
    }

    #[test]
    fn buffer_bound_is_enforced() {
        let mut crypto = CryptoStream::new(8);
        crypto.insert(0, Bytes::from_static(b"12345")).unwrap();
        assert_eq!(crypto.insert(5, Bytes::from_static(b"67890")), Err(CryptoBufferError::TooLarge));
    }

    #[test]
    fn earlier_overlap_preserves_the_existing_tail() {
        let mut crypto = CryptoStream::new(1024);
        crypto.insert(10, Bytes::from_static(b"0123456789")).unwrap();
        crypto.insert(0, Bytes::from_static(b"abcdefghijklmno")).unwrap();
        let mut out = Vec::new();
        while let Some(chunk) = crypto.take_contiguous() {
            out.extend_from_slice(&chunk);
        }
        assert_eq!(out, b"abcdefghijklmno56789");
    }

    #[test]
    fn chunk_count_is_bounded() {
        let mut crypto = CryptoStream::with_chunks(1024 * 1024, 16);
        for index in 0..64u64 {
            let result = crypto.insert(1_000 + index * 2, Bytes::from_static(b"x"));
            if result.is_err() {
                assert!(crypto.chunk_count() <= 16);
                return;
            }
        }
        panic!("chunk cap was not enforced");
    }
}
