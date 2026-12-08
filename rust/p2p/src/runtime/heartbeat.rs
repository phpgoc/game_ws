use std::time::Duration;

use super::message_queue::Sender;
use tokio_tungstenite::tungstenite::Message;

pub(super) async fn run(sender: Sender, heartbeat_interval: Duration) {
    let mut interval = tokio::time::interval(heartbeat_interval);
    // 调度恢复后只发送当前心跳，避免补发过期 tick 挤满信令发送队列。
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        interval.tick().await;
        if sender.send(Message::Ping(Vec::new().into())).is_err() {
            break;
        }
    }
}

#[cfg(test)]
mod tests;
