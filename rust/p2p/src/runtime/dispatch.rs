use std::ops::{Deref, DerefMut};

use tokio::sync::MutexGuard;

use super::{Delivery, SignalingState};

/// 状态变更及基于它选出的接收方，必须持锁到消息全部写入有界队列。
/// 这里不等待网络；权限查询也必须在取得此锁之前完成。
#[must_use = "room changes must be delivered before releasing their state lock"]
pub(super) struct PendingDispatch<'a> {
    pub(super) messages: Vec<Delivery>,
    _state: Option<MutexGuard<'a, SignalingState>>,
}

impl<'a> PendingDispatch<'a> {
    pub(super) fn ordered(messages: Vec<Delivery>, state: MutexGuard<'a, SignalingState>) -> Self {
        Self {
            messages,
            _state: Some(state),
        }
    }

    pub(super) fn deliver(self) {
        let Self { messages, _state } = self;
        for delivery in messages {
            let _ = delivery.sender.send(delivery.message);
        }
        drop(_state);
    }
}

impl From<Vec<Delivery>> for PendingDispatch<'_> {
    fn from(messages: Vec<Delivery>) -> Self {
        Self {
            messages,
            _state: None,
        }
    }
}

impl Deref for PendingDispatch<'_> {
    type Target = Vec<Delivery>;

    fn deref(&self) -> &Self::Target {
        &self.messages
    }
}

impl DerefMut for PendingDispatch<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.messages
    }
}
