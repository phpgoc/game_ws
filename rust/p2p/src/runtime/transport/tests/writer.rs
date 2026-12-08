use super::*;
use std::{
    io,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};

use futures_util::Sink;
use tokio::sync::Semaphore;
use tokio_tungstenite::tungstenite::Message;

use crate::runtime::{
    message_queue::{SendError, message_channel},
    outbound::write_messages,
};

#[derive(Clone, Copy)]
enum Failure {
    Ready,
    Send,
    Flush,
    Cancel,
}

struct FailingSink {
    failure: Failure,
    flushing: Arc<Notify>,
    dropped: Arc<AtomicBool>,
}

impl Drop for FailingSink {
    fn drop(&mut self) {
        self.dropped.store(true, Ordering::SeqCst);
    }
}

impl Sink<Message> for FailingSink {
    type Error = io::Error;

    fn poll_ready(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        assert!(
            !matches!(self.failure, Failure::Ready),
            "injected ready panic"
        );
        Poll::Ready(Ok(()))
    }

    fn start_send(self: Pin<&mut Self>, _: Message) -> Result<(), Self::Error> {
        assert!(
            !matches!(self.failure, Failure::Send),
            "injected send panic"
        );
        Ok(())
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        assert!(
            !matches!(self.failure, Failure::Flush),
            "injected flush panic"
        );
        self.flushing.notify_one();
        Poll::Pending
    }

    fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.poll_flush(cx)
    }
}

#[tokio::test]
async fn failed_writer_notifies_pending_work_and_reclaims_only_its_queued_and_inflight_bytes() {
    for failure in [
        Failure::Ready,
        Failure::Send,
        Failure::Flush,
        Failure::Cancel,
    ] {
        let budget = Arc::new(Semaphore::new(12));
        let (disconnect, disconnected) = watch::channel(false);
        let (sender, receiver) = message_channel(4, 12, disconnect.clone());
        let sender = sender.with_runtime_budget(budget.clone());
        let (healthy_disconnect, healthy_disconnected) = watch::channel(false);
        let (healthy, mut healthy_rx) = message_channel(4, 12, healthy_disconnect);
        let healthy = healthy.with_runtime_budget(budget.clone());
        sender.send(Message::Text("1234".into())).unwrap();
        sender.send(Message::Text("5678".into())).unwrap();
        healthy.send(Message::Text("live".into())).unwrap();
        assert_eq!(budget.available_permits(), 0);

        // 模拟已进入异步等待的请求：断线必须取消它，而非等待业务期限到期。
        let (request_owner, mut request_released) = tokio::sync::oneshot::channel::<()>();
        let mut cancellation = disconnected.clone();
        let waiting = async move {
            tokio::select! {
                biased;
                _ = cancellation.changed() => {},
                _ = async move {
                    let _request_owner = request_owner;
                    pending::<()>().await;
                } => unreachable!(),
            }
        };
        tokio::pin!(waiting);
        assert!(futures_util::poll!(&mut waiting).is_pending());
        assert!(matches!(
            request_released.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));

        let dropped = Arc::new(AtomicBool::new(false));
        let flushing = Arc::new(Notify::new());
        let task = spawn(
            write_messages(
                FailingSink {
                    failure,
                    flushing: flushing.clone(),
                    dropped: dropped.clone(),
                },
                receiver,
                disconnect.clone(),
                Duration::from_secs(60),
            ),
            disconnect.clone(),
        );
        if matches!(failure, Failure::Cancel) {
            tokio::time::timeout(Duration::from_secs(1), flushing.notified())
                .await
                .unwrap();
            assert_eq!(
                budget.available_permits(),
                0,
                "inflight write retains its reservation"
            );
            task.abort();
        }
        let error = tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(error.is_cancelled(), matches!(failure, Failure::Cancel));
        assert_eq!(error.is_panic(), !matches!(failure, Failure::Cancel));
        assert!(dropped.load(Ordering::SeqCst));
        assert_eq!(budget.available_permits(), 8);
        // 其他任务仍持有断线 sender；不能依靠 watch 通道关闭唤醒主连接。
        assert!(
            *disconnected.borrow(),
            "writer failure must notify pending connection work"
        );
        tokio::time::timeout(Duration::from_secs(1), waiting)
            .await
            .unwrap();
        assert!(matches!(
            request_released.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Closed)
        ));
        assert_eq!(
            sender.send(Message::Text("late".into())),
            Err(SendError::Closed)
        );
        assert!(!*healthy_disconnected.borrow());
        assert_eq!(
            healthy_rx.recv().await.unwrap().message,
            Message::Text("live".into())
        );
        healthy.send(Message::Text("next".into())).unwrap();
        assert_eq!(
            healthy_rx.recv().await.unwrap().message,
            Message::Text("next".into())
        );
        assert_eq!(budget.available_permits(), 12);
    }
}
