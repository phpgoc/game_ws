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

use super::*;
use crate::runtime::{outbound::write_messages, runtime_session_sender_channel_with_budget};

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
async fn writer_panic_or_cancellation_releases_queued_and_inflight_bytes_and_cancels_waiting_work()
{
    for failure in [
        Failure::Ready,
        Failure::Send,
        Failure::Flush,
        Failure::Cancel,
    ] {
        let budget = Arc::new(Semaphore::new(12));
        let (sender, receiver, mut disconnected) =
            runtime_session_sender_channel_with_budget(4, budget.clone());
        let (healthy, mut healthy_rx, healthy_disconnected) =
            runtime_session_sender_channel_with_budget(4, budget.clone());
        sender.send(Message::Text("1234".into())).unwrap();
        sender.send(Message::Text("5678".into())).unwrap();
        healthy.send(Message::Text("live".into())).unwrap();
        assert_eq!(budget.available_permits(), 0);

        let (_stop, mut signal) = runtime_stop_channel();
        let waiting = tokio::spawn(async move {
            lifecycle::while_connected(pending::<()>(), &mut signal, &mut disconnected).await
        });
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
                sender.disconnect.clone(),
                Duration::from_secs(60),
            ),
            sender.disconnect.clone(),
        );
        if matches!(failure, Failure::Cancel) {
            tokio::time::timeout(Duration::from_secs(1), flushing.notified())
                .await
                .unwrap();
            assert_eq!(
                budget.available_permits(),
                0,
                "inflight write must retain its reservation"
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
        assert_eq!(
            budget.available_permits(),
            8,
            "failed writer must return both reservations"
        );
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), waiting)
                .await
                .unwrap()
                .unwrap(),
            None
        );
        assert_eq!(
            sender.send(Message::Text("late".into())),
            Err(SessionSendError::Closed)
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
