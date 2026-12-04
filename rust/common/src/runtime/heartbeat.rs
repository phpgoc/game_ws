use std::time::Duration;

use super::SessionSender;
use tokio_tungstenite::tungstenite::Message;

pub(super) async fn run(sender: SessionSender, interval: Duration) {
    let mut ticker = tokio::time::interval(interval);
    // 运行时暂停后只发送当前心跳，避免追补过期 tick 挤满健康连接的队列。
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        ticker.tick().await;
        if sender.send(Message::Ping(Vec::new().into())).is_err() {
            break;
        }
    }
}

#[cfg(test)]
mod tests;
