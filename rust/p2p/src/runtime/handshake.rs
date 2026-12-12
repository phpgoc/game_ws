use std::{sync::Arc, time::Duration};

use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore},
    time::Instant,
};

pub(super) const MAX_CONCURRENT_HANDSHAKES: usize = 256;
const REPORT_INTERVAL: Duration = Duration::from_secs(1);

pub(super) struct HandshakeAdmission {
    pub(super) slots: Arc<Semaphore>,
    last_report: Instant,
    rejected: u64,
}

impl HandshakeAdmission {
    pub(super) fn new() -> Self {
        Self {
            slots: Arc::new(Semaphore::new(MAX_CONCURRENT_HANDSHAKES)),
            last_report: Instant::now(),
            rejected: 0,
        }
    }

    pub(super) fn try_acquire(&mut self) -> Option<OwnedSemaphorePermit> {
        match Arc::clone(&self.slots).try_acquire_owned() {
            Ok(permit) => Some(permit),
            Err(_) => {
                self.rejected = self.rejected.saturating_add(1);
                self.report_if_due();
                None
            }
        }
    }

    pub(super) fn report_if_due(&mut self) {
        if self.rejected == 0 || self.last_report.elapsed() < REPORT_INTERVAL {
            return;
        }
        self.last_report = Instant::now();
        self.report();
    }

    fn report(&mut self) {
        let rejected_handshakes = std::mem::take(&mut self.rejected);
        if rejected_handshakes == 0 {
            return;
        }
        #[cfg(feature = "official")]
        tracing::warn!(
            target: "lan_game_security",
            rejected_handshakes,
            max_handshakes = MAX_CONCURRENT_HANDSHAKES,
            "P2P handshake limit reached; excess connections closed"
        );
        #[cfg(not(feature = "official"))]
        eprintln!(
            "P2P handshake limit reached: rejected {rejected_handshakes} excess connections (max {MAX_CONCURRENT_HANDSHAKES})"
        );
    }
}

impl Drop for HandshakeAdmission {
    fn drop(&mut self) {
        self.report();
    }
}

#[cfg(test)]
#[path = "handshake/tests.rs"]
mod tests;
