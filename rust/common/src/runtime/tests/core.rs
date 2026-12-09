use std::{collections::HashMap, sync::mpsc::sync_channel, time::Duration};

use share_type_public::GameId;
use share_type_public::{WsResponseCode, WsWithoutDataResponse};
use tokio_tungstenite::tungstenite::Message;

use crate::{
    ClientRequest, Dispatch, GameSettings, RoomService, SessionId, game_state::SharedGameState,
};

use super::{
    GameHandler, INBOUND_MESSAGE_BURST, MessageRateLimiter, RuntimeConfig, SessionSendError,
    annotate_request_id, request_id_from_data, run_room_runtime_until_stopped_with_ready,
    runtime_stop_channel, session_sender_channel,
};

pub(super) struct TestHandler;

#[test]
fn inbound_rate_limiter_rejects_messages_past_burst() {
    let mut limiter = MessageRateLimiter::new();
    for _ in 0..INBOUND_MESSAGE_BURST as usize {
        assert!(limiter.allow());
    }
    assert!(!limiter.allow());
}

#[test]
fn request_id_is_echoed_on_private_response_only() {
    let mut dispatch = Dispatch {
        messages: vec![crate::Delivery {
            recipient: 7,
            payload: crate::OutboundPayload::Response(crate::RequestResponse::WithoutData(
                WsWithoutDataResponse {
                    request_id: None,
                    route: 10,
                    code: WsResponseCode::NO_PERMISSION,
                },
            )),
        }],
    };
    let request_id = request_id_from_data(&serde_json::json!({"request_id": "req-1"}));
    annotate_request_id(&mut dispatch, 7, 10, request_id.as_deref());
    let crate::OutboundPayload::Response(crate::RequestResponse::WithoutData(response)) =
        &dispatch.messages[0].payload
    else {
        panic!("expected response");
    };
    assert_eq!(response.request_id.as_deref(), Some("req-1"));
}

#[tokio::test]
async fn full_outbound_queue_signals_disconnect() {
    let (sender, _rx, mut disconnected) = session_sender_channel(1);

    assert!(sender.send(Message::Text("first".into())).is_ok());
    assert_eq!(
        sender.send(Message::Text("second".into())),
        Err(SessionSendError::Full)
    );
    disconnected.changed().await.unwrap();
    assert!(*disconnected.borrow());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runtime_reports_ready_and_stops_cleanly() {
    let (stop_handle, stop_signal) = runtime_stop_channel();
    let (ready_tx, ready_rx) = sync_channel(1);
    let runtime = tokio::spawn(run_room_runtime_until_stopped_with_ready(
        RuntimeConfig {
            service_name: "test",
            listen_addr: "127.0.0.1:0".to_string(),
            idle_timeout: Duration::from_secs(1),
            heartbeat_interval: Duration::from_secs(1),
        },
        TestHandler,
        stop_signal,
        ready_tx,
    ));

    let stats = ready_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(stats.client_count().await, 0);
    assert_eq!(stats.room_count().await, 0);

    stop_handle.stop();
    let stopped_stats = runtime.await.unwrap().unwrap();
    assert_eq!(stopped_stats.client_count().await, 0);
    assert_eq!(stopped_stats.room_count().await, 0);
}

impl GameHandler for TestHandler {
    fn build_game_state(&self) -> Box<dyn crate::game_state::GameState> {
        Box::new(SharedGameState::new())
    }

    fn build_room_settings(&self) -> crate::SettingsBuilderResult {
        (GameSettings::new(1, 4), HashMap::new())
    }

    fn game_id(&self) -> GameId {
        GameId::ALL
    }

    fn handle_game_request(
        &mut self,
        _room_service: &mut RoomService,
        _session_id: SessionId,
        _request: ClientRequest,
    ) -> Dispatch {
        Dispatch::default()
    }
}
