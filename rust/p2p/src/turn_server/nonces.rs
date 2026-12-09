use std::{collections::HashMap, time::Duration};

use tokio::{sync::Mutex, time::Instant};

pub(super) const MAX_NONCES: usize = 4096;
// 与 turn::server::request 的认证有效期保持一致，回收未被客户端再次提交的 nonce。
pub(super) const NONCE_LIFETIME: Duration = Duration::from_secs(3600);
pub(super) const SWEEP_INTERVAL: Duration = Duration::from_secs(60);

pub(super) async fn maintain(nonces: &Mutex<HashMap<String, Instant>>, now: Instant) {
    let mut nonces = nonces.lock().await;
    nonces.retain(|_, created| now.saturating_duration_since(*created) < NONCE_LIFETIME);
}

pub(super) async fn reserve_challenge(nonces: &Mutex<HashMap<String, Instant>>) {
    let mut nonces = nonces.lock().await;
    if nonces.len() < MAX_NONCES {
        return;
    }
    // 该函数对每个 UDP 数据报调用；过期扫描由定时维护执行，不能在这里逐包全表扫描。
    // 满载时批量淘汰最早的四分之一，将筛选成本摊到后续挑战上。
    // 被淘汰的客户端会按 TURN 原有的 438 Stale Nonce 流程重新获取挑战。
    let mut oldest: Vec<_> = nonces
        .iter()
        .map(|(key, time)| (key.clone(), *time))
        .collect();
    let count = nonces.len() - MAX_NONCES * 3 / 4;
    oldest.select_nth_unstable_by(count, |left, right| {
        left.1.cmp(&right.1).then_with(|| left.0.cmp(&right.0))
    });
    for (key, _) in oldest.into_iter().take(count) {
        nonces.remove(&key);
    }
}

#[cfg(test)]
mod tests;
