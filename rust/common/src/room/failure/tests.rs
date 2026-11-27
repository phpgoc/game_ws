use super::*;
use crate::{ClientRequest, GameSettings};
use share_type_public::{GameId, Routes, WsResponseCode};
use std::collections::HashMap;

fn join(service: &mut RoomService, session: SessionId, key: &str) {
    service.connect(session);
    let result = service.handle_common_request(session, &ClientRequest {
        route: Routes::JOIN as i32,
        data: serde_json::json!({"game_id":GameId::LANDLORD as i32, "password":key, "name":format!("user-{session}")}),
    }, GameId::LANDLORD, || (GameSettings::new(1, 4), HashMap::new())).unwrap();
    assert!(result.messages.iter().any(|message| matches!(&message.payload,
        crate::OutboundPayload::Response(crate::RequestResponse::WithData(response)) if response.code as i32 == WsResponseCode::JOINED as i32)));
}

#[test]
fn failed_game_request_retires_original_room_after_actor_has_left() {
    let mut service = RoomService::default();
    join(&mut service, 1, "damaged");
    join(&mut service, 2, "damaged");
    let token = service.game_request_failure_token(1).unwrap();
    let old = service.room_common_state("damaged").unwrap();
    service.sessions.get_mut(&1).unwrap().room_key = None;
    let dispatch = service.retire_failed_game_request(token, 1).unwrap();
    assert!(!service.room_exists("damaged"));
    assert_eq!(service.room_key_of(2), None);
    assert_eq!(dispatch.messages.len(), 1);
    assert_eq!(dispatch.messages[0].recipient, 2);
    assert!(old.lock().unwrap().stop_requested);
}

#[test]
fn failed_old_game_request_does_not_retire_recreated_room_with_same_key() {
    let mut service = RoomService::default();
    join(&mut service, 1, "reused");
    let token = service.game_request_failure_token(1).unwrap();
    let identity = service.room_identity("reused").unwrap();
    let old = service.room_common_state("reused").unwrap();
    service.retire_room("reused", true, None).unwrap();
    join(&mut service, 2, "reused");
    let new = service.room_common_state("reused").unwrap();
    assert!(service.retire_failed_game_request(token, 1).is_none());
    assert!(
        service
            .retire_failed_background_game("reused", &identity)
            .is_none()
    );
    assert!(service.room_exists("reused"));
    assert_eq!(service.room_key_of(2).as_deref(), Some("reused"));
    assert!(old.lock().unwrap().stop_requested);
    assert!(!new.lock().unwrap().stop_requested);
}

#[test]
fn failed_unbound_game_request_has_no_room_to_retire() {
    let mut service = RoomService::default();
    service.connect(1);
    join(&mut service, 2, "healthy");
    assert!(service.game_request_failure_token(1).is_none());
    assert!(service.game_request_failure_token(999).is_none());
    assert!(service.room_exists("healthy"));
}
