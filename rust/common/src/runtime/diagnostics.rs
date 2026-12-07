use std::net::SocketAddr;

use crate::{SessionId, TransportError};

pub(super) fn invalid_frame(session_id: SessionId, peer: SocketAddr, error: &TransportError) {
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
