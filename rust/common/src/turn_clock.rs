use std::time::Duration;

use tokio::time::Instant;

use crate::{CommonGameState, SessionId};

const TURN_LIMIT: Duration = Duration::from_secs(30);

/// 谁是地主和娘娘共用的真人出牌时钟。只在牌局锁内同步，暂停期间保留已用时间。
#[derive(Default)]
pub struct HumanTurnClock {
    seat: Option<(usize, SessionId, u64)>,
    running_since: Option<Instant>,
    elapsed: Duration,
}

impl HumanTurnClock {
    pub fn sync(&mut self, common: &CommonGameState, position: Option<usize>, now: Instant) {
        let seat = position.and_then(|p| {
            let (session, _) = common.players.get(&p)?;
            if common.stop_requested
                || common.is_disconnected(p)
                || common.is_away(p)
                || common.is_ai_position(p)
                || common.is_ai_takeover_position(p)
            {
                return None;
            }
            Some((p, *session, common.automatic_control_token(p).1))
        });
        if self.seat != seat {
            self.seat = seat;
            self.elapsed = Duration::ZERO;
        } else if let Some(start) = self.running_since {
            self.elapsed += now.saturating_duration_since(start);
        }
        self.running_since = (seat.is_some() && !common.paused).then_some(now);
    }

    /// 读取最近一次同步的期限，供真人输入和后台托管使用同一判定。
    pub fn expired_seat(&self) -> Option<usize> {
        let (position, _, _) = self.seat?;
        (self.running_since.is_some() && self.elapsed >= TURN_LIMIT).then_some(position)
    }
}

#[cfg(test)]
mod tests;
