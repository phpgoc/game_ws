use std::net::SocketAddr;

use crate::{SessionId, TransportError};
use tokio_tungstenite::tungstenite::Error as WebSocketError;

const MAX_LOGGED_INVALID_FRAMES: u64 = 4;

pub(super) struct InvalidFrameDiagnostics {
    session_id: SessionId,
    peer: SocketAddr,
    logged: u64,
    suppressed: u64,
}

impl InvalidFrameDiagnostics {
    pub(super) fn new(session_id: SessionId, peer: SocketAddr) -> Self {
        Self {
            session_id,
            peer,
            logged: 0,
            suppressed: 0,
        }
    }

    pub(super) fn record(&mut self, error: &TransportError) {
        if self.logged < MAX_LOGGED_INVALID_FRAMES {
            self.logged += 1;
            invalid_frame(self.session_id, self.peer, error);
        } else {
            self.suppressed = self.suppressed.saturating_add(1);
        }
    }

    pub(super) fn finish(self) {
        if self.suppressed > 0 {
            tracing::warn!(
                target: "lan_game_security",
                session_id = self.session_id,
                peer = %self.peer,
                suppressed = self.suppressed,
                "suppressed invalid ws frame diagnostics"
            );
        }
    }
}

fn invalid_frame(session_id: SessionId, peer: SocketAddr, error: &TransportError) {
    // Serde's Display/Debug error can include the rejected client value.
    // Keep diagnostics independent of that value's contents and length.
    match error {
        TransportError::Json(error) => tracing::warn!(
            target: "lan_game_security",
            session_id,
            peer = %peer,
            frame_error = "json",
            json_category = ?error.classify(),
            line = error.line(),
            column = error.column(),
            "invalid ws frame, ignored"
        ),
        TransportError::BinaryFrame => tracing::warn!(
            target: "lan_game_security",
            session_id,
            peer = %peer,
            frame_error = "binary",
            "invalid ws frame, ignored"
        ),
    }
}

pub(super) fn connection_reset(session_id: SessionId, peer: SocketAddr, error: &WebSocketError) {
    let transport_error = match error {
        WebSocketError::ConnectionClosed => "connection_closed",
        WebSocketError::AlreadyClosed => "already_closed",
        WebSocketError::Io(_) => "io",
        WebSocketError::Tls(_) => "tls",
        WebSocketError::Capacity(_) => "capacity",
        WebSocketError::Protocol(_) => "protocol",
        WebSocketError::WriteBufferFull(_) => "write_buffer_full",
        WebSocketError::Utf8(_) => "utf8",
        WebSocketError::AttackAttempt => "attack_attempt",
        WebSocketError::Url(_) => "url",
        _ => "other",
    };
    tracing::debug!(
        session_id,
        peer = %peer,
        transport_error,
        "connection reset, treating as disconnect"
    );
}
