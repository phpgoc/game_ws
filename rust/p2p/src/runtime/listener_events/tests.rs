use super::*;
use std::future::{pending, ready};

use futures_util::FutureExt;

async fn completed_connections(count: usize) -> JoinSet<()> {
    let mut tasks = JoinSet::new();
    let handles: Vec<_> = (0..count).map(|_| tasks.spawn(async {})).collect();
    while handles.iter().any(|task| !task.is_finished()) {
        tokio::task::yield_now().await;
    }
    tasks
}

#[tokio::test]
async fn busy_listener_alternates_accepts_and_completed_connection_cleanup() {
    let mut events = ListenerEvents::new();
    let mut connections = completed_connections(32).await;
    for index in 0..32 {
        assert!(matches!(
            events.next(ready(index), &mut connections, pending()).await,
            ListenerEvent::Accepted(value) if value == index
        ));
        assert!(matches!(
            events.next(ready(index), &mut connections, pending()).await,
            ListenerEvent::Reaped(Ok(()))
        ));
    }
    assert!(connections.is_empty());
}

#[tokio::test]
async fn pending_or_empty_connection_set_never_blocks_a_ready_accept() {
    let mut events = ListenerEvents::new();
    let mut connections = JoinSet::new();
    for _ in 0..2 {
        assert!(matches!(
            events.next(ready(()), &mut connections, pending()).await,
            ListenerEvent::Accepted(())
        ));
    }
    let task = connections.spawn(pending::<()>());
    assert!(matches!(
        events.next(ready(()), &mut connections, pending()).await,
        ListenerEvent::Accepted(())
    ));
    task.abort();
    while !task.is_finished() {
        tokio::task::yield_now().await;
    }
    let ListenerEvent::Reaped(Err(error)) = events
        .next(pending::<()>(), &mut connections, pending())
        .await
    else {
        panic!("a cancelled connection must be reaped even when accept is pending");
    };
    assert!(error.is_cancelled());
}

#[tokio::test]
async fn stop_preempts_both_ready_sources_without_consuming_either() {
    let mut events = ListenerEvents::new();
    let mut connections = completed_connections(1).await;
    assert!(matches!(
        events.next(ready(()), &mut connections, pending()).await,
        ListenerEvent::Accepted(())
    ));
    // 此时轮到回收；停止不能因偏好哪条分支而被延迟。
    for _ in 0..2 {
        assert!(matches!(
            events.next(ready(()), &mut connections, ready(())).await,
            ListenerEvent::Stopped
        ));
        assert_eq!(connections.len(), 1);
    }
    assert!(matches!(
        events.next(ready(()), &mut connections, pending()).await,
        ListenerEvent::Reaped(Ok(()))
    ));
}

#[tokio::test]
async fn cancelled_wait_keeps_the_next_ready_event_and_rotation() {
    let mut events = ListenerEvents::new();
    let mut connections = JoinSet::new();
    assert!(
        events
            .next(pending::<()>(), &mut connections, pending())
            .now_or_never()
            .is_none()
    );
    connections = completed_connections(1).await;
    assert!(matches!(
        events.next(ready(()), &mut connections, pending()).await,
        ListenerEvent::Accepted(())
    ));
    assert!(matches!(
        events.next(ready(()), &mut connections, pending()).await,
        ListenerEvent::Reaped(Ok(()))
    ));
}
