//! Bounded CRYPTO stream reassembly.

use alloc::collections::VecDeque;

use bytes::{Buf, Bytes};

use crate::proto::varint::MAX;

/// A CRYPTO reassembly failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CryptoBufferError {
    /// The offset or length exceeds the QUIC maximum.
    OffsetOverflow,
    /// The out-of-order buffer exceeded its configured bound.
    TooLarge,
}

/// A bounded CRYPTO stream for one packet-number space.
#[derive(Debug)]
pub struct CryptoStream {
    chunks: VecDeque<(u64, Bytes)>,
    read_offset: u64,
    buffered: usize,
    max_buffer: usize,
}

impl CryptoStream {
    /// Creates a stream with a byte bound.
    pub fn new(max_buffer: usize) -> Self {
        Self {
            chunks: VecDeque::new(),
            read_offset: 0,
            buffered: 0,
            max_buffer: max_buffer.max(1),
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
        let mut remove_end = idx;
        while let Some((chunk_offset, _chunk)) = self.chunks.get(remove_end) {
            if *chunk_offset >= new_end {
                break;
            }
            remove_end += 1;
        }
        for _ in idx..remove_end {
            if let Some((_, chunk)) = self.chunks.remove(idx) {
                self.buffered = self.buffered.saturating_sub(chunk.len());
            }
        }
        self.chunks.push_back((offset, data));
        self.chunks
            .make_contiguous()
            .sort_unstable_by_key(|(offset, _)| *offset);
        self.buffered = self.chunks.iter().map(|(_, data)| data.len()).sum();
        if self.buffered > self.max_buffer {
            return Err(CryptoBufferError::TooLarge);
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
            if skip >= data.len() {
                let (_, data) = self.chunks.pop_front()?;
                self.buffered = self.buffered.saturating_sub(data.len());
                continue;
            }
            let mut data = self.chunks.pop_front()?.1;
            if skip > 0 {
                data.advance(skip);
            }
            self.buffered = self.buffered.saturating_sub(data.len());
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
}
