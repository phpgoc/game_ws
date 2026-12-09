use std::net::SocketAddr;

use tokio_tungstenite::tungstenite::Error as WebSocketError;

// 错误的 Display/Debug 可能含原始帧、HTTP 正文或调用方附带的上下文。
// 只按类型分类，避免客户端内容影响日志长度及正文。
fn websocket_error_kind(error: &WebSocketError) -> &'static str {
    match error {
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
        WebSocketError::Http(_) => "http",
        WebSocketError::HttpFormat(_) => "http_format",
    }
}

fn connection_error_kind(error: &anyhow::Error) -> &'static str {
    if let Some(error) = error.downcast_ref::<WebSocketError>() {
        websocket_error_kind(error)
    } else if error.is::<tokio::time::error::Elapsed>() {
        "handshake_timeout"
    } else {
        "other"
    }
}

#[cfg(feature = "official")]
pub(super) fn read_failed(session_id: u64, peer: SocketAddr, error: &WebSocketError) {
    let transport_error = websocket_error_kind(error);
    tracing::debug!(
        session_id,
        peer = %peer,
        transport_error,
        "p2p websocket read failed"
    );
}

pub(super) fn connection_failed(session_id: u64, peer: SocketAddr, error: &anyhow::Error) {
    let transport_error = connection_error_kind(error);
    #[cfg(feature = "official")]
    tracing::debug!(
        session_id,
        peer = %peer,
        transport_error,
        "p2p connection ended with transport error"
    );
    #[cfg(not(feature = "official"))]
    eprintln!("p2p session {session_id} connection from {peer} failed ({transport_error})");
}

#[cfg(test)]
#[path = "tests/transport_diagnostics.rs"]
mod tests;
