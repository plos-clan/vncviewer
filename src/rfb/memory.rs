use std::io;
use std::pin::Pin;
use std::task::{Context, Poll, ready};

use bytes::BytesMut;
use tokio::io::{AsyncRead, AsyncReadExt, ReadBuf};
use tokio::sync::mpsc;
use tokio_util::task::AbortOnDropHandle;

use super::{RfbResult, VncError};

pub(super) const BUFFER_BYTES: usize = 128 * 1024 * 1024;
pub(super) const TEXT_BYTES: usize = 8 * 1024 * 1024;
pub(super) const METADATA_BYTES: usize = 64 * 1024;

#[derive(Default)]
pub(super) struct Buffer(Vec<u8>);

impl Buffer {
    pub fn writable(&mut self, length: usize) -> RfbResult<&mut [u8]> {
        if length > BUFFER_BYTES {
            return Err(VncError::ResourceLimit);
        }
        if length > self.0.len() {
            self.0.try_reserve(length - self.0.len())?;
            self.0.resize(length, 0);
        }
        Ok(&mut self.0[..length])
    }
}

pub(super) trait PayloadRead: AsyncRead + Unpin {
    async fn payload<'a>(
        &'a mut self,
        length: usize,
        scratch: &'a mut Buffer,
    ) -> RfbResult<&'a [u8]>;

    async fn tight_block<'a>(&'a mut self, buf: &'a mut Buffer) -> RfbResult<&'a [u8]> {
        let mut length = 0;
        for shift in [0, 7] {
            let byte = self.read_u8().await?;
            length |= usize::from(byte & 127) << shift;
            if byte & 128 == 0 {
                return self.payload(length, buf).await;
            }
        }
        length |= usize::from(self.read_u8().await?) << 14;
        self.payload(length, buf).await
    }
}

impl PayloadRead for &[u8] {
    async fn payload<'a>(
        &'a mut self,
        length: usize,
        _scratch: &'a mut Buffer,
    ) -> RfbResult<&'a [u8]> {
        self.split_off(..length).ok_or(VncError::InvalidImageData)
    }
}

pub(super) trait TextRead: AsyncRead + Unpin {
    async fn read_text(&mut self, maximum: usize) -> RfbResult<String> {
        let length = self.read_u32().await? as usize;
        if length > maximum {
            return Err(VncError::ResourceLimit);
        }
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(length)?;
        bytes.resize(length, 0);
        self.read_exact(&mut bytes).await?;
        match String::from_utf8(bytes) {
            Ok(text) => Ok(text),
            Err(error) => Ok(String::from_utf8_lossy(error.as_bytes()).into_owned()),
        }
    }
}

impl<S: AsyncRead + Unpin> TextRead for S {}

pub(super) struct ReadAhead {
    ready: mpsc::Receiver<io::Result<BytesMut>>,
    recycle: mpsc::Sender<BytesMut>,
    block: BytesMut,
    offset: usize,
    _reader: AbortOnDropHandle<()>,
}

impl ReadAhead {
    const DEPTH: usize = 4;
    const BLOCK: usize = 64 * 1024;

    pub fn start(input: impl AsyncRead + Unpin + Send + 'static) -> Self {
        let (tx, ready) = mpsc::channel(Self::DEPTH);
        let (recycle, free) = mpsc::channel::<BytesMut>(Self::DEPTH);
        let incoming = Self::read(input, tx, free);
        let worker = tokio::spawn(incoming);
        Self {
            ready,
            recycle,
            block: BytesMut::new(),
            offset: 0,
            _reader: AbortOnDropHandle::new(worker),
        }
    }

    async fn read(
        mut input: impl AsyncRead + Unpin,
        tx: mpsc::Sender<io::Result<BytesMut>>,
        mut free: mpsc::Receiver<BytesMut>,
    ) {
        while let Ok(slot) = tx.reserve().await {
            let mut block = free
                .try_recv()
                .unwrap_or_else(|_| BytesMut::with_capacity(Self::BLOCK));
            match input.read_buf(&mut block).await {
                Ok(0) => break,
                Ok(_) => slot.send(Ok(block)),
                Err(error) => {
                    slot.send(Err(error));
                    break;
                }
            }
        }
    }

    fn refill(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.offset < self.block.len() {
            return Poll::Ready(Ok(()));
        }
        let Some(next) = ready!(self.ready.poll_recv(cx)) else {
            return Poll::Ready(Ok(()));
        };
        let mut used = std::mem::replace(&mut self.block, next?);
        self.offset = 0;
        if !used.is_empty() {
            used.clear();
            let _ = self.recycle.try_send(used);
        }
        Poll::Ready(Ok(()))
    }
}

impl AsyncRead for ReadAhead {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        out: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if out.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        ready!(self.refill(cx))?;
        let start = self.offset;
        let count = out.remaining().min(self.block.len() - start);
        self.offset += count;
        out.put_slice(&self.block[start..self.offset]);
        Poll::Ready(Ok(()))
    }
}

impl PayloadRead for ReadAhead {
    async fn payload<'a>(
        &'a mut self,
        length: usize,
        scratch: &'a mut Buffer,
    ) -> RfbResult<&'a [u8]> {
        if (1..=Self::BLOCK).contains(&length) {
            std::future::poll_fn(|cx| self.refill(cx)).await?;
        }
        let start = self.offset;
        if length <= self.block.len() - start {
            self.offset += length;
            return Ok(&self.block[start..self.offset]);
        }
        let data = scratch.writable(length)?;
        self.read_exact(data).await?;
        Ok(data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn invalid_lengths_fail_without_waiting_for_the_payload() {
        let (rx, _tx) = tokio::io::simplex(64);
        let mut reader = ReadAhead::start(rx);
        let mut buffer = Buffer::default();
        let read = reader.payload(BUFFER_BYTES + 1, &mut buffer);
        let result = tokio::time::timeout(std::time::Duration::ZERO, read).await;
        assert!(matches!(result, Ok(Err(VncError::ResourceLimit))));
    }

    #[tokio::test]
    async fn queued_blocks_support_borrowed_and_split_payloads() {
        let size = ReadAhead::BLOCK;
        let bytes: Vec<u8> = (0..size * 9).map(|i| i as u8).collect();
        let mut input = ReadAhead::start(io::Cursor::new(bytes.clone()));
        let mut buffer = Buffer::default();
        let data = input.payload(13, &mut buffer).await.unwrap();
        assert_eq!(data, &bytes[..13]);
        assert!(buffer.0.is_empty());
        let data = input.payload(size * 8, &mut buffer).await.unwrap();
        assert_eq!(data, &bytes[13..13 + size * 8]);
        assert_eq!(input.read_u8().await.unwrap(), 13);
        assert!(input.payload(size, &mut buffer).await.is_err());
    }
}
