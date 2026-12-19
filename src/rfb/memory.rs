use tokio::io::{AsyncRead, AsyncReadExt, BufReader};

use super::VncError;

pub(super) const BUFFER_BYTES: usize = 128 * 1024 * 1024;
pub(super) const TEXT_BYTES: usize = 8 * 1024 * 1024;
pub(super) const METADATA_BYTES: usize = 64 * 1024;

#[derive(Default)]
pub(super) struct Buffer(Vec<u8>);

impl Buffer {
    pub fn writable(&mut self, length: usize) -> Result<&mut [u8], VncError> {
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
    ) -> Result<&'a [u8], VncError>;

    async fn tight_block<'a>(&'a mut self, scratch: &'a mut Buffer) -> Result<&'a [u8], VncError> {
        let mut length = 0;
        for shift in [0, 7] {
            let byte = self.read_u8().await?;
            length |= usize::from(byte & 127) << shift;
            if byte & 128 == 0 {
                return self.payload(length, scratch).await;
            }
        }
        length |= usize::from(self.read_u8().await?) << 14;
        self.payload(length, scratch).await
    }
}

impl PayloadRead for &[u8] {
    async fn payload<'a>(
        &'a mut self,
        length: usize,
        _: &'a mut Buffer,
    ) -> Result<&'a [u8], VncError> {
        self.split_off(..length).ok_or(VncError::InvalidImageData)
    }
}

impl<R: AsyncRead + Unpin> PayloadRead for BufReader<R> {
    async fn payload<'a>(
        &'a mut self,
        length: usize,
        scratch: &'a mut Buffer,
    ) -> Result<&'a [u8], VncError> {
        let data = scratch.writable(length)?;
        self.read_exact(data).await?;
        Ok(data)
    }
}

pub(super) trait TextRead: AsyncRead + Unpin {
    async fn read_text(&mut self, maximum: usize) -> Result<String, VncError> {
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
