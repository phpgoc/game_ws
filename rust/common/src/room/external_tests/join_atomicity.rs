use super::*;

const ROOM: &str = "join-identity-room";

fn join(
    service: &mut RoomService,
    session_id: u64,
    name: &str,
    room: &str,
    user_id: Option<i32>,
) -> Dispatch {
    service
        .handle_common_request_with_game_identity(
            session_id,
            &WsRequest {
                route: Routes::JOIN as i32,
                data: json!({
                    "name": name,
                    "password": room,
                    "game_id": GameId::LANDLORD as i32,
                    "session_id": format!("token-{name}"),
                }),
            },
            |game| game == GameId::LANDLORD,
            user_id,
            settings_with_options,
        )
        .unwrap()
}

#[test]
fn rejected_join_keeps_the_bound_official_identity() {
    for (name, room) in [("renamed", ROOM), ("owner", "different-room")] {
        let mut service = RoomService::default();
        let accepted = join(&mut service, 1, "owner", ROOM, Some(41));
        assert!(has_response(
            &accepted,
            Routes::JOIN,
            WsResponseCode::JOINED
        ));
        let before = service.official_start_identity(1).unwrap();

        let rejected = join(&mut service, 1, name, room, Some(42));
        assert!(has_response(
            &rejected,
            Routes::JOIN,
            WsResponseCode::NO_PERMISSION,
        ));
        assert_eq!(service.official_start_identity(1), Some(before));
        assert_eq!(service.room_key_of(1).as_deref(), Some(ROOM));
        assert_eq!(service.session_name(1), "owner");
        assert_eq!(service.session_position(1), Some(0));
        assert_eq!(service.room_count(), 1);
    }
}

#[test]
fn duplicate_name_rejection_does_not_store_an_unbound_identity() {
    let mut service = RoomService::default();
    join(&mut service, 1, "owner", ROOM, Some(41));
    service.connect(2);
    let rejected = join(&mut service, 2, "owner", ROOM, Some(42));
    assert!(has_response(
        &rejected,
        Routes::JOIN,
        WsResponseCode::NO_PERMISSION,
    ));
    let session = service.sessions.get(&2).unwrap();
    assert!(session.official_user_id.is_none());
    assert!(session.official_session_id.is_none());
    assert!(session.room_key.is_none());
    assert!(session.position.is_none());
}

#[test]
fn a_rejected_identity_cannot_leak_into_a_later_self_hosted_join() {
    let mut service = RoomService::default();
    join(&mut service, 1, "owner", ROOM, Some(41));
    join(&mut service, 2, "owner", ROOM, Some(42));
    let accepted = join(&mut service, 2, "guest", ROOM, None);
    assert!(has_response(
        &accepted,
        Routes::JOIN,
        WsResponseCode::JOINED
    ));
    let entry = service.rooms.get(ROOM).unwrap();
    assert!(!entry.official_user_ids_by_position.contains_key(&1));
    assert!(service.sessions[&2].official_user_id.is_none());
}

#[test]
fn repeated_join_cannot_replace_the_user_bound_to_the_seat() {
    let mut service = RoomService::default();
    join(&mut service, 1, "owner", ROOM, Some(41));
    let before = service.official_start_identity(1).unwrap();
    let rejected = join(&mut service, 1, "owner", ROOM, Some(42));
    assert!(has_response(
        &rejected,
        Routes::JOIN,
        WsResponseCode::NO_PERMISSION,
    ));
    assert_eq!(service.official_start_identity(1), Some(before));
}

#[test]
fn full_room_rejection_leaves_the_new_session_unbound() {
    let mut service = RoomService::default();
    for session in 1..=4 {
        let accepted = join(
            &mut service,
            session,
            &format!("player-{session}"),
            ROOM,
            Some(session as i32),
        );
        assert!(has_response(
            &accepted,
            Routes::JOIN,
            WsResponseCode::JOINED
        ));
    }
    let members = service.room_members(ROOM);
    let rejected = join(&mut service, 5, "overflow", ROOM, Some(5));
    assert!(has_response(
        &rejected,
        Routes::JOIN,
        WsResponseCode::NO_PERMISSION,
    ));
    assert!(service.sessions[&5].official_user_id.is_none());
    assert_eq!(service.room_key_of(5), None);
    assert_eq!(service.session_position(5), None);
    assert_eq!(service.room_members(ROOM), members);
}

#[test]
fn client_generated_token_recovers_a_join_when_its_response_is_lost() {
    let mut service = RoomService::default();
    let token = "ab".repeat(32);
    let joined = service
        .handle_common_request_with_game_identity(
            1,
            &WsRequest {
                route: Routes::JOIN as i32,
                data: json!({
                    "name": "owner",
                    "password": "lost-initial-response",
                    "game_id": GameId::LANDLORD as i32,
                    "rejoin_token": token,
                }),
            },
            |game| game == GameId::LANDLORD,
            None,
            settings_with_options,
        )
        .unwrap();
    assert!(has_response(&joined, Routes::JOIN, WsResponseCode::JOINED));
    let token_is_returned = joined
        .messages
        .iter()
        .any(|delivery| match &delivery.payload {
            OutboundPayload::Response(RequestResponse::WithData(response)) => {
                response.data["rejoin_token"].as_str() == Some(token.as_str())
            }
            _ => false,
        });
    assert!(token_is_returned);
    drop(joined);
    service.disconnect(1);

    let recovered = service
        .handle_common_request_with_game_identity(
            2,
            &WsRequest {
                route: Routes::JOIN as i32,
                data: json!({
                    "name": "owner",
                    "password": "lost-initial-response",
                    "game_id": GameId::LANDLORD as i32,
                    "rejoin_token": token,
                }),
            },
            |game| game == GameId::LANDLORD,
            None,
            settings_with_options,
        )
        .unwrap();
    assert!(has_response(
        &recovered,
        Routes::JOIN,
        WsResponseCode::JOINED
    ));
    assert_eq!(
        service.room_key_of(2).as_deref(),
        Some("lost-initial-response")
    );
    assert_eq!(service.session_position(2), Some(0));
}

#[test]
fn malformed_rejoin_token_is_rejected_before_creating_a_room() {
    let mut service = RoomService::default();
    let rejected = service
        .handle_common_request_with_game_identity(
            1,
            &WsRequest {
                route: Routes::JOIN as i32,
                data: json!({
                    "name": "owner",
                    "password": "malformed-token-room",
                    "game_id": GameId::LANDLORD as i32,
                    "rejoin_token": "zz".repeat(32),
                }),
            },
            |game| game == GameId::LANDLORD,
            None,
            settings_with_options,
        )
        .unwrap();

    assert!(has_response(
        &rejected,
        Routes::JOIN,
        WsResponseCode::ERROR_FORMAT
    ));
    assert_eq!(service.room_count(), 0);
}

#[test]
fn failed_room_switch_preserves_the_existing_membership() {
    let mut service = RoomService::default();
    let joined = join(&mut service, 1, "owner", "current-room", None);
    assert!(has_response(&joined, Routes::JOIN, WsResponseCode::JOINED));

    for session in 2..=5 {
        let accepted = join(
            &mut service,
            session,
            &format!("target-{session}"),
            "full-target-room",
            None,
        );
        assert!(has_response(
            &accepted,
            Routes::JOIN,
            WsResponseCode::JOINED
        ));
    }
    let existing_members = service.room_members("current-room");

    let rejected = join(&mut service, 1, "owner", "full-target-room", None);
    assert!(has_response(
        &rejected,
        Routes::JOIN,
        WsResponseCode::NO_PERMISSION
    ));
    assert_eq!(service.room_key_of(1).as_deref(), Some("current-room"));
    assert_eq!(service.room_members("current-room"), existing_members);
    assert_eq!(service.room_count(), 2);
}

#[test]
fn successful_join_commits_the_verified_identity_to_the_session_and_seat() {
    let mut service = RoomService::default();
    join(&mut service, 1, "owner", ROOM, Some(41));
    let accepted = join(&mut service, 2, "guest", ROOM, Some(42));
    assert!(has_response(
        &accepted,
        Routes::JOIN,
        WsResponseCode::JOINED
    ));
    assert_eq!(service.sessions[&2].official_user_id, Some(42));
    assert_eq!(
        service.sessions[&2].official_session_id.as_deref(),
        Some("token-guest")
    );
    assert_eq!(
        service.rooms[ROOM].official_user_ids_by_position.get(&1),
        Some(&42)
    );
}
