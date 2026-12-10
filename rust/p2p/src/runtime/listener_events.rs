use std::future::Future;

use tokio::task::{JoinError, JoinSet};

pub(super) enum ListenerEvent<T> {
    Accepted(T),
    Reaped(Result<(), JoinError>),
    Stopped,
}

pub(super) struct ListenerEvents {
    accept_next: bool,
}

impl ListenerEvents {
    pub(super) fn new() -> Self {
        Self { accept_next: true }
    }

    pub(super) async fn next<T>(
        &mut self,
        accept: impl Future<Output = T>,
        connections: &mut JoinSet<()>,
        stop: impl Future<Output = ()>,
    ) -> ListenerEvent<T> {
        tokio::pin!(accept);
        let event = tokio::select! {
            biased;
            _ = stop => ListenerEvent::Stopped,
            event = async {
                // 两边都就绪时交替处理；一边等待时不阻塞另一边。停止仍始终优先。
                if self.accept_next {
                    tokio::select! {
                        biased;
                        accepted = &mut accept => ListenerEvent::Accepted(accepted),
                        Some(result) = connections.join_next(), if !connections.is_empty() => {
                            ListenerEvent::Reaped(result)
                        }
                    }
                } else {
                    tokio::select! {
                        biased;
                        Some(result) = connections.join_next(), if !connections.is_empty() => {
                            ListenerEvent::Reaped(result)
                        }
                        accepted = &mut accept => ListenerEvent::Accepted(accepted),
                    }
                }
            } => event,
        };
        match &event {
            ListenerEvent::Accepted(_) => self.accept_next = false,
            ListenerEvent::Reaped(_) => self.accept_next = true,
            ListenerEvent::Stopped => {}
        }
        event
    }
}

#[cfg(test)]
mod tests;
