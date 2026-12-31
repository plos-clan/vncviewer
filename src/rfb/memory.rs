use std::io;
use std::pin::Pin;
use std::task::{Context, Poll, ready};
use std::time::{Duration, Instant};

use bytes::BytesMut;
use tokio::io::{AsyncRead, AsyncReadExt, ReadBuf};
use tokio::sync::mpsc;
use tokio_util::task::AbortOnDropHandle;

use super::{RfbResult, VncError};

pub(super) const BUFFER_BYTES: usize = 128 * 1024 * 1024;
pub(super) const UPDATE_HEADER_BYTES: usize = 64 * 1024 * 1024;
pub(super) const TEXT_BYTES: usize = 8 * 1024 * 1024;
pub(super) const METADATA_BYTES: usize = 64 * 1024;

#[derive(Default)]
pub(super) struct Buffer(Vec<u8>);

impl Buffer {
    pub(super) fn writable(&mut self, length: usize) -> RfbResult<&mut [u8]> {
        if length > BUFFER_BYTES {
            return Err(VncError::DecodedSize {
                length,
                limit: BUFFER_BYTES,
            });
        }
        if length > self.0.len() {
            let reserve = length.next_power_of_two().min(BUFFER_BYTES);
            self.0.try_reserve_exact(reserve - self.0.len())?;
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
            return Err(VncError::TextSize { length, maximum });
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
    blocked: Option<Instant>,
    pub(super) wait: Duration,
    _reader: AbortOnDropHandle<()>,
}

impl ReadAhead {
    const DEPTH: usize = 4;
    const BLOCK: usize = 64 * 1024;

    pub(super) fn start(input: impl AsyncRead + Unpin + Send + 'static) -> Self {
        let (tx, ready) = mpsc::channel(Self::DEPTH);
        let (recycle, free) = mpsc::channel::<BytesMut>(Self::DEPTH);
        let incoming = Self::read(input, tx, free);
        let worker = tokio::spawn(incoming);
        Self {
            ready,
            recycle,
            block: BytesMut::new(),
            offset: 0,
            blocked: None,
            wait: Duration::ZERO,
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
            if let Err(error) = input.read_buf(&mut block).await {
                slot.send(Err(error));
                break;
            }
            if block.is_empty() {
                break;
            }
            slot.send(Ok(block));
        }
    }

    fn refill(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.offset < self.block.len() {
            return Poll::Ready(Ok(()));
        }
        let Poll::Ready(next) = self.ready.poll_recv(cx) else {
            self.blocked.get_or_insert_with(Instant::now);
            return Poll::Pending;
        };
        if let Some(since) = self.blocked.take() {
            self.wait += since.elapsed();
        }
        let Some(next) = next else {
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
        if length > BUFFER_BYTES {
            let limit = BUFFER_BYTES;
            return Err(VncError::Payload { length, limit });
        }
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
