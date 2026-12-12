use std::{net::SocketAddr, time::Duration};
use tokio::time::Instant;

const MAX_LOGGED_INVALID_FRAMES: u64 = 4;
const CONNECTION_LIMIT_REPORT_INTERVAL: Duration = Duration::from_secs(1);

pub(super) struct ConnectionLimitDiagnostics {
    last_report: Instant,
    pending: u64,
}

impl ConnectionLimitDiagnostics {
    pub(super) fn new() -> Self {
        Self {
            last_report: Instant::now(),
            pending: 0,
        }
    }

    pub(super) fn record(&mut self) -> Option<u64> {
        self.record_at(Instant::now())
    }

    fn record_at(&mut self, now: Instant) -> Option<u64> {
        self.pending = self.pending.saturating_add(1);
        self.report_due_at(now)
    }

    pub(super) fn report_due(&mut self) -> Option<u64> {
        self.report_due_at(Instant::now())
    }

    fn report_due_at(&mut self, now: Instant) -> Option<u64> {
        if self.pending == 0
            || now.saturating_duration_since(self.last_report) < CONNECTION_LIMIT_REPORT_INTERVAL
        {
            return None;
        }
        self.last_report = now;
        Some(std::mem::take(&mut self.pending))
    }

    pub(super) fn finish(self) -> Option<u64> {
        (self.pending > 0).then_some(self.pending)
    }
}

pub(super) fn report_connection_limit(rejected_connections: u64, max_connections: usize) {
    #[cfg(feature = "official")]
    tracing::warn!(
        target: "lan_game_security",
        rejected_connections,
        max_connections,
        "P2P connection limit reached; excess connections closed"
    );
    #[cfg(not(feature = "official"))]
    eprintln!(
        "P2P connection limit reached: rejected {rejected_connections} excess connections (max {max_connections})"
    );
}

pub(super) struct ConnectionFrameDiagnostics {
    session_id: u64,
    peer: SocketAddr,
    logged: u64,
    suppressed: u64,
}

impl ConnectionFrameDiagnostics {
    pub(super) fn new(session_id: u64, peer: SocketAddr) -> Self {
        Self {
            session_id,
            peer,
            logged: 0,
            suppressed: 0,
        }
    }

    pub(super) fn record(&mut self, frame_error: &'static str) {
        if self.logged >= MAX_LOGGED_INVALID_FRAMES {
            self.suppressed = self.suppressed.saturating_add(1);
            return;
        }
        self.logged += 1;
        log_invalid_frame(self.session_id, self.peer, frame_error);
    }

    pub(super) fn finish(self) -> Option<u64> {
        if self.suppressed == 0 {
            return None;
        }
        #[cfg(feature = "official")]
        tracing::warn!(
            target: "lan_game_security",
            session_id = self.session_id,
            peer = %self.peer,
            suppressed = self.suppressed,
            "suppressed invalid P2P websocket frame diagnostics"
        );
        #[cfg(not(feature = "official"))]
        eprintln!(
            "P2P session {} from {} suppressed {} invalid frame diagnostics",
            self.session_id, self.peer, self.suppressed
        );
        Some(self.suppressed)
    }
}

fn log_invalid_frame(session_id: u64, peer: SocketAddr, frame_error: &'static str) {
    #[cfg(feature = "official")]
    tracing::warn!(
        target: "lan_game_security",
        session_id,
        peer = %peer,
        frame_error,
        "invalid P2P websocket frame rejected"
    );
    #[cfg(not(feature = "official"))]
    eprintln!("invalid P2P websocket frame ({frame_error}) for session {session_id} from {peer}");
}

#[cfg(test)]
#[path = "diagnostics/tests.rs"]
mod tests;
