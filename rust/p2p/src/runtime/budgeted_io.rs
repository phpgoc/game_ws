use std::{
    future::Future,
    io,
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard},
    task::{Context, Poll},
};

use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    sync::{AcquireError, OwnedSemaphorePermit, Semaphore},
};

pub(super) const READ_CHUNK_BYTES: usize = 4 * 1024;

type PermitFuture =
    Pin<Box<dyn Future<Output = Result<OwnedSemaphorePermit, AcquireError>> + Send>>;

#[derive(Clone)]
pub(super) struct ReadBudget(Arc<Mutex<ReadBudgetState>>);

#[derive(Default)]
struct ReadBudgetState {
    permits: Vec<OwnedSemaphorePermit>,
    frames: WebSocketFrameTracker,
}

impl ReadBudget {
    pub(super) fn take(&self) -> Vec<OwnedSemaphorePermit> {
        std::mem::take(&mut self.state().permits)
    }

    pub(super) fn clear(&self) {
        drop(self.take());
    }

    fn state(&self) -> MutexGuard<'_, ReadBudgetState> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn record(&self, bytes: &[u8], permit: OwnedSemaphorePermit) {
        let mut state = self.state();
        if state.frames.contains_data_frame(bytes) {
            state.permits.push(permit);
        }
    }

    #[cfg(test)]
    fn assume_websocket_frames(&self) {
        self.state().frames.upgraded = true;
    }
}

// 从 HTTP upgrade 分隔符开始跟踪帧边界，只保留可能进入应用消息的读取额度。
#[derive(Default)]
struct WebSocketFrameTracker {
    upgraded: bool,
    http_tail: [u8; 4],
    http_tail_len: usize,
    header: [u8; 14],
    header_len: usize,
    header_needed: usize,
    payload_remaining: Option<u64>,
    current_is_data: bool,
}

impl WebSocketFrameTracker {
    fn contains_data_frame(&mut self, bytes: &[u8]) -> bool {
        const HTTP_END: [u8; 4] = *b"\r\n\r\n";
        let mut contains_data = false;
        let mut offset = 0;

        while offset < bytes.len() {
            if !self.upgraded {
                let byte = bytes[offset];
                offset += 1;
                if self.http_tail_len < self.http_tail.len() {
                    self.http_tail[self.http_tail_len] = byte;
                    self.http_tail_len += 1;
                } else {
                    self.http_tail.copy_within(1.., 0);
                    self.http_tail[3] = byte;
                }
                if self.http_tail_len == self.http_tail.len() && self.http_tail == HTTP_END {
                    self.upgraded = true;
                }
                continue;
            }

            if let Some(remaining) = self.payload_remaining {
                let available = bytes.len() - offset;
                let consumed = remaining.min(available as u64) as usize;
                contains_data |= self.current_is_data && consumed > 0;
                offset += consumed;
                if consumed as u64 == remaining {
                    self.reset_frame();
                } else {
                    self.payload_remaining = Some(remaining - consumed as u64);
                }
                continue;
            }

            let byte = bytes[offset];
            offset += 1;
            if self.header_len == 0 {
                let opcode = byte & 0x0f;
                self.current_is_data = !matches!(opcode, 0x8..=0xA);
                contains_data |= self.current_is_data;
            } else if self.current_is_data {
                contains_data = true;
            }
            self.header[self.header_len] = byte;
            self.header_len += 1;

            if self.header_len == 2 {
                let extended_length = match self.header[1] & 0x7f {
                    126 => 2,
                    127 => 8,
                    _ => 0,
                };
                let mask_length = if self.header[1] & 0x80 != 0 { 4 } else { 0 };
                self.header_needed = 2 + extended_length + mask_length;
            }

            if self.header_len == self.header_needed {
                let payload_length = match self.header[1] & 0x7f {
                    126 => u16::from_be_bytes([self.header[2], self.header[3]]) as u64,
                    127 => u64::from_be_bytes(self.header[2..10].try_into().unwrap()),
                    length => length as u64,
                };
                if payload_length == 0 {
                    self.reset_frame();
                } else {
                    self.payload_remaining = Some(payload_length);
                }
            }
        }

        contains_data
    }

    fn reset_frame(&mut self) {
        self.header_len = 0;
        self.header_needed = 2;
        self.payload_remaining = None;
        self.current_is_data = false;
    }
}

pub(super) struct BudgetedIo<S> {
    inner: S,
    budget: Arc<Semaphore>,
    permit_future: Option<PermitFuture>,
    read_budget: ReadBudget,
}

impl<S> BudgetedIo<S> {
    pub(super) fn new(inner: S, budget: Arc<Semaphore>) -> (Self, ReadBudget) {
        let read_budget = ReadBudget(Arc::new(Mutex::new(ReadBudgetState::default())));
        (
            Self {
                inner,
                budget,
                permit_future: None,
                read_budget: read_budget.clone(),
            },
            read_budget,
        )
    }

    fn poll_read_permit(
        &mut self,
        cx: &mut Context<'_>,
        bytes: usize,
    ) -> Poll<io::Result<OwnedSemaphorePermit>> {
        if let Some(future) = self.permit_future.as_mut() {
            let result = future.as_mut().poll(cx);
            if result.is_ready() {
                self.permit_future = None;
            }
            return result
                .map(|result| result.map_err(|error| io::Error::other(error.to_string())));
        }

        let permit_count = bytes as u32;
        match Arc::clone(&self.budget).try_acquire_many_owned(permit_count) {
            Ok(permit) => Poll::Ready(Ok(permit)),
            Err(_) => {
                let mut future: PermitFuture =
                    Box::pin(Arc::clone(&self.budget).acquire_many_owned(permit_count));
                match future.as_mut().poll(cx) {
                    Poll::Ready(Ok(permit)) => Poll::Ready(Ok(permit)),
                    Poll::Ready(Err(error)) => {
                        Poll::Ready(Err(io::Error::other(error.to_string())))
                    }
                    Poll::Pending => {
                        self.permit_future = Some(future);
                        Poll::Pending
                    }
                }
            }
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for BudgetedIo<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let requested = buf.remaining().min(READ_CHUNK_BYTES);
        if requested == 0 {
            return Poll::Ready(Ok(()));
        }

        let mut permit = match self.poll_read_permit(cx, requested) {
            Poll::Ready(Ok(permit)) => permit,
            Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
            Poll::Pending => return Poll::Pending,
        };
        let capacity = requested.min(permit.num_permits());
        let mut limited = buf.take(capacity);
        let result = Pin::new(&mut self.inner).poll_read(cx, &mut limited);
        let bytes_read = limited.filled().len();

        match result {
            Poll::Ready(Ok(())) => {
                if bytes_read == 0 {
                    drop(limited);
                    drop(permit);
                } else {
                    if let Some(unused) = permit.num_permits().checked_sub(bytes_read) {
                        drop(permit.split(unused));
                    }
                    self.read_budget.record(limited.filled(), permit);
                    drop(limited);
                    buf.advance(bytes_read);
                    return Poll::Ready(Ok(()));
                }
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Err(error)) => {
                drop(limited);
                drop(permit);
                Poll::Ready(Err(error))
            }
            Poll::Pending => {
                drop(limited);
                drop(permit);
                Poll::Pending
            }
        }
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for BudgetedIo<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write_vectored(cx, bufs)
    }
}

#[cfg(test)]
#[path = "tests/budgeted_io.rs"]
mod tests;
