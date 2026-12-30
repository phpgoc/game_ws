//! 牌桌和 P2P 信令共用的 WebSocket 入站传输额度和分片接收期限。
use std::{
    collections::VecDeque,
    future::Future,
    io,
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard},
    task::{Context, Poll},
    time::Duration,
};

use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    sync::{AcquireError, OwnedSemaphorePermit, Semaphore},
    time::Instant,
};

pub(super) const READ_CHUNK_BYTES: usize = 4 * 1024;

type PermitFuture =
    Pin<Box<dyn Future<Output = Result<OwnedSemaphorePermit, AcquireError>> + Send>>;

#[derive(Clone)]
pub(super) struct ReadBudget(Arc<Mutex<ReadBudgetState>>);

#[derive(Default)]
struct ReadBudgetState {
    permit: Option<OwnedSemaphorePermit>,
    completed: VecDeque<usize>,
    frames: WebSocketFrameTracker,
    incomplete_since: Option<Instant>,
}

impl ReadBudget {
    /// 等待第一片时使用连接空闲期限。收到数据后，后续控制帧不能延长这条消息的期限。
    pub(super) async fn read_with_timeout<F: Future>(
        &self,
        idle: Duration,
        read: F,
    ) -> Result<F::Output, ()> {
        let started = self.state().incomplete_since;
        let remaining = started.map_or(idle, |at| idle.saturating_sub(at.elapsed()));
        if remaining.is_zero() {
            return Err(());
        }
        let result = tokio::time::timeout(remaining, read)
            .await
            .map_err(|_| ())?;
        // 数据与超时同轮就绪时，不能放行已经过期的尾片。
        if started.is_some_and(|at| at.elapsed() >= idle) {
            return Err(());
        }
        Ok(result)
    }

    pub(super) fn take(&self) -> Option<OwnedSemaphorePermit> {
        let mut state = self.state();
        let size = state.completed.pop_front()?;
        let permit = state.permit.as_mut()?;
        if permit.num_permits() == size {
            state.permit.take()
        } else {
            permit.split(size)
        }
    }

    pub(super) fn clear(&self) {
        *self.state() = ReadBudgetState::default();
    }

    fn state(&self) -> MutexGuard<'_, ReadBudgetState> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn record(&self, bytes: &[u8], mut permit: OwnedSemaphorePermit) {
        let mut state = self.state();
        let ReadBudgetState {
            frames,
            completed,
            incomplete_since,
            ..
        } = &mut *state;
        // 一个读取块可能跨过多条消息。仅记录完整消息的长度，未完成的分片继续计费。
        let before = completed.len();
        let charged = frames.track(bytes, completed);
        if frames.message_bytes == 0 {
            *incomplete_since = None;
        } else if incomplete_since.is_none() || completed.len() != before {
            *incomplete_since = Some(Instant::now());
        }
        if charged != 0 {
            let unused = permit.num_permits() - charged;
            if unused != 0 {
                drop(permit.split(unused));
            }
            // 本连接的读取额度均来自同一信号量，分片再多也只保留一个凭据。
            match &mut state.permit {
                Some(held) => held.merge(permit),
                None => state.permit = Some(permit),
            }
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
    message_bytes: usize,
}

impl WebSocketFrameTracker {
    fn track(&mut self, bytes: &[u8], completed: &mut VecDeque<usize>) -> usize {
        const HTTP_END: [u8; 4] = *b"\r\n\r\n";
        let mut charged = 0;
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
                if self.current_is_data {
                    charged += consumed;
                    self.message_bytes += consumed;
                }
                offset += consumed;
                if consumed as u64 == remaining {
                    self.finish_frame(completed);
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
            }
            if self.current_is_data {
                charged += 1;
                self.message_bytes += 1;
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
                    self.finish_frame(completed);
                } else {
                    self.payload_remaining = Some(payload_length);
                }
            }
        }

        charged
    }

    fn finish_frame(&mut self, completed: &mut VecDeque<usize>) {
        if self.current_is_data && self.header[0] & 0x80 != 0 {
            completed.push_back(std::mem::take(&mut self.message_bytes));
        }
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

        let permit_count = bytes.min(self.budget.available_permits()).max(1) as u32;
        match Arc::clone(&self.budget).try_acquire_many_owned(permit_count) {
            Ok(permit) => Poll::Ready(Ok(permit)),
            Err(_) => {
                // 只排队等一个字节，避免帧尾本可读完却和其他读取器互等整块额度。
                let mut future: PermitFuture = Box::pin(Arc::clone(&self.budget).acquire_owned());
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

        let mut permit = std::task::ready!(self.poll_read_permit(cx, requested))?;
        // 唤醒时尽量补满本轮读取，但不能扣着已有额度等待更多额度。
        if permit.num_permits() < requested {
            let extra = (requested - permit.num_permits()).min(self.budget.available_permits());
            if extra != 0
                && let Ok(additional) = self.budget.clone().try_acquire_many_owned(extra as u32)
            {
                permit.merge(additional);
            }
        }
        let capacity = requested.min(permit.num_permits());
        // 子 ReadBuf 不会更新外层已初始化长度；先在外层初始化本次可读的部分。
        let mut limited = ReadBuf::new(buf.initialize_unfilled_to(capacity));
        std::task::ready!(Pin::new(&mut self.inner).poll_read(cx, &mut limited))?;
        let bytes_read = limited.filled().len();
        if bytes_read != 0 {
            self.read_budget.record(limited.filled(), permit);
            buf.advance(bytes_read);
        }
        Poll::Ready(Ok(()))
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
