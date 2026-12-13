//! Async stream handles for the Tokio facade.

use bytes::Bytes;

use crate::{
    connection::{ClosedStream, Connection},
    protocol::{
        assembler::Chunk,
        error::{ReadError, WriteError},
        stream::StreamId,
    },
};

/// The sending half of a QUIC stream.
#[derive(Clone)]
pub struct SendStream {
    connection: Connection,
    id: StreamId,
}

impl SendStream {
    pub(crate) fn new(connection: Connection, id: StreamId) -> Self {
        Self {
            connection,
            id,
        }
    }

    /// Returns the stream ID.
    pub fn id(&self) -> StreamId {
        self.id
    }

    /// Returns whether the peer asked us to stop sending.
    pub async fn is_stopped(&self) -> bool {
        self.connection.is_stopped(self.id).await
    }

    /// Writes all bytes to the stream.
    pub async fn write_all(&mut self, data: &[u8]) -> Result<(), WriteError> {
        self.connection.write_all(self.id, data).await
    }

    /// Writes all bytes to the stream, taking ownership without copying.
    pub async fn write_bytes(&mut self, data: Bytes) -> Result<(), WriteError> {
        self.connection.write_bytes(self.id, data).await
    }

    /// Finishes the stream.
    pub fn finish(&mut self) -> Result<(), ClosedStream> {
        self.connection.finish(self.id)
    }

    /// Resets the stream.
    pub fn reset(&mut self, code: u64) -> Result<(), ClosedStream> {
        self.connection.reset(self.id, code)
    }
}

impl core::fmt::Debug for SendStream {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SendStream").field("id", &self.id).finish()
    }
}

/// The receiving half of a QUIC stream.
#[derive(Clone)]
pub struct RecvStream {
    connection: Connection,
    id: StreamId,
}

impl RecvStream {
    pub(crate) fn new(connection: Connection, id: StreamId) -> Self {
        Self {
            connection,
            id,
        }
    }

    /// Returns the stream ID.
    pub fn id(&self) -> StreamId {
        self.id
    }

    /// Returns whether the peer reset this stream.
    pub async fn is_reset(&self) -> bool {
        self.connection.is_reset(self.id).await
    }

    /// Reads up to `buf.len()` bytes.
    pub async fn read(&mut self, buf: &mut [u8]) -> Result<Option<usize>, ReadError> {
        self.connection.read(self.id, buf).await
    }

    /// Reads the next chunk.
    pub async fn read_chunk(&mut self, max: usize, ordered: bool) -> Result<Option<Chunk>, ReadError> {
        self.connection.read_chunk(self.id, max, ordered).await
    }

    /// Fills `buf` completely.
    pub async fn read_exact(&mut self, buf: &mut [u8]) -> Result<(), crate::ReadExactError> {
        let mut offset = 0usize;
        while offset < buf.len() {
            match self.read(&mut buf[offset..]).await {
                Ok(Some(0)) | Ok(None) => {
                    return Err(crate::ReadExactError::FinishedEarly(offset));
                }
                Ok(Some(n)) => offset += n,
                Err(error) => return Err(crate::ReadExactError::ReadError(error)),
            }
        }
        Ok(())
    }

    /// Requests STOP_SENDING on the stream.
    pub fn stop(&mut self, code: u64) -> Result<(), ClosedStream> {
        self.connection.stop(self.id, code)
    }
}

impl core::fmt::Debug for RecvStream {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("RecvStream").field("id", &self.id).finish()
    }
}
