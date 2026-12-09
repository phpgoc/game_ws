use std::net::SocketAddr;

const MAX_LOGGED_INVALID_FRAMES: u64 = 4;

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
