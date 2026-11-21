use super::*;
use share_type_public::WsSettingPayload;

const ROOM: &str = "atomic-settings";

fn snapshot(service: &RoomService) -> (HashMap<String, i32>, Value) {
    let entry = service.rooms.get(ROOM).expect("room exists");
    (
        entry.configs.clone(),
        serde_json::to_value(&entry.param_descriptions).unwrap(),
    )
}

fn assert_rejected_batch_is_atomic(invalid_param: Option<GameParam>, invalid_value: i32) {
    let mut service = RoomService::default();
    join_member(&mut service, 1, "owner", ROOM, "owner-session");
    let mut payload = WsSettingPayload {
        current_configs: HashMap::from([("alpha".to_owned(), 3), ("beta".to_owned(), 3)]),
    };
    // Use the map's actual order without inserting/removing entries: the valid
    // change must precede the invalid field, regardless of the random hash seed.
    let keys: Vec<_> = payload.current_configs.keys().cloned().collect();
    let entry = service.rooms.get_mut(ROOM).unwrap();
    entry.configs.insert(keys[0].clone(), 2);
    entry.param_descriptions.insert(
        keys[0].clone(),
        GameParam::Range(GameParamRange {
            default: 2,
            min: 1,
            max: 4,
        }),
    );
    if let Some(param) = invalid_param {
        let default = match &param {
            GameParam::Range(range) => range.default,
            GameParam::Enum(item) => item.default as i32,
        };
        entry.configs.insert(keys[1].clone(), default);
        entry.param_descriptions.insert(keys[1].clone(), param);
    }
    *payload.current_configs.get_mut(&keys[1]).unwrap() = invalid_value;
    let before = snapshot(&service);

    assert!(service.update_room_settings(1, &payload).is_err());
    assert_eq!(
        snapshot(&service),
        before,
        "rejected settings must preserve configs and every parameter default"
    );
}

#[test]
fn unknown_setting_does_not_commit_earlier_valid_changes() {
    assert_rejected_batch_is_atomic(None, 3);
}

#[test]
fn range_below_minimum_does_not_commit_earlier_valid_changes() {
    assert_rejected_batch_is_atomic(
        Some(GameParam::Range(GameParamRange {
            default: 2,
            min: 1,
            max: 4,
        })),
        0,
    );
}

#[test]
fn range_above_maximum_does_not_commit_earlier_valid_changes() {
    assert_rejected_batch_is_atomic(
        Some(GameParam::Range(GameParamRange {
            default: 2,
            min: 1,
            max: 4,
        })),
        5,
    );
}

#[test]
fn negative_enum_does_not_commit_earlier_valid_changes() {
    assert_rejected_batch_is_atomic(
        Some(GameParam::Enum(GameParamEnum {
            default: 0,
            options: vec!["normal".to_owned(), "fast".to_owned()],
        })),
        -1,
    );
}

#[test]
fn enum_past_options_does_not_commit_earlier_valid_changes() {
    assert_rejected_batch_is_atomic(
        Some(GameParam::Enum(GameParamEnum {
            default: 0,
            options: vec!["normal".to_owned(), "fast".to_owned()],
        })),
        2,
    );
}

#[test]
fn empty_enum_does_not_commit_earlier_valid_changes() {
    assert_rejected_batch_is_atomic(
        Some(GameParam::Enum(GameParamEnum {
            default: 0,
            options: Vec::new(),
        })),
        0,
    );
}

fn join_later(service: &mut RoomService) -> Value {
    let dispatch = common_request(
        service,
        3,
        Routes::JOIN,
        json!({
            "name": "later",
            "password": ROOM,
            "game_id": GameId::LANDLORD as i32,
        }),
    );
    dispatch
        .messages
        .iter()
        .find_map(|delivery| match &delivery.payload {
            OutboundPayload::Response(RequestResponse::WithData(response))
                if delivery.recipient == 3
                    && response.route == Routes::JOIN as i32
                    && response.code as i32 == WsResponseCode::JOINED as i32 =>
            {
                Some(response.data.clone())
            }
            _ => None,
        })
        .expect("later player receives room settings")
}

#[test]
fn rejected_setting_routes_preserve_settings_without_broadcasting() {
    for patch in [
        json!({"rounds": 3, "settlement_time": 12, "unknown": 1}),
        json!({"rounds": 0, "mode": 1, "settlement_time": 12}),
        json!({"rounds": 5, "mode": 1, "settlement_time": 12}),
        json!({"rounds": 3, "mode": -1, "settlement_time": 12}),
        json!({"rounds": 3, "mode": 2, "settlement_time": 12}),
    ] {
        let mut service = RoomService::default();
        join_member(&mut service, 1, "owner", ROOM, "owner-session");
        join_member(&mut service, 2, "guest", ROOM, "guest-session");
        let before = snapshot(&service);
        let dispatch = common_request(
            &mut service,
            1,
            Routes::SETTING,
            json!({"current_configs": patch}),
        );
        assert!(has_response(
            &dispatch,
            Routes::SETTING,
            WsResponseCode::ERROR_FORMAT,
        ));
        assert!(!has_event(&dispatch, WsCode::SETTING));
        assert_eq!(dispatch.messages.len(), 1);
        assert_eq!(dispatch.messages[0].recipient, 1);
        assert_eq!(snapshot(&service), before);
        let joined = join_later(&mut service);
        assert_eq!(joined["current_configs"], json!(before.0));
        assert_eq!(joined["param_descriptions"], before.1);
        assert_eq!(snapshot(&service), before);
    }
}

#[test]
fn valid_setting_batch_commits_and_broadcasts_the_complete_configuration() {
    let mut service = RoomService::default();
    join_member(&mut service, 1, "owner", ROOM, "owner-session");
    join_member(&mut service, 2, "guest", ROOM, "guest-session");
    let expected = json!({"rounds": 4, "mode": 1, "settlement_time": 9});
    let dispatch = common_request(
        &mut service,
        1,
        Routes::SETTING,
        json!({"current_configs": {"rounds": 4, "mode": 1}}),
    );
    assert!(has_response(&dispatch, Routes::SETTING, WsResponseCode::OK));
    assert_eq!(dispatch.messages.len(), 2);
    for delivery in &dispatch.messages {
        match &delivery.payload {
            OutboundPayload::Response(RequestResponse::WithData(response)) => {
                assert_eq!(delivery.recipient, 1);
                assert_eq!(response.data["current_configs"], expected);
            }
            OutboundPayload::Event(event) => {
                assert_eq!(delivery.recipient, 2);
                assert_eq!(event.code, WsCode::SETTING as i32);
                assert_eq!(event.data["current_configs"], expected);
            }
            _ => panic!("settings must be returned with data"),
        }
    }
    let after = snapshot(&service);
    assert_eq!(json!(after.0), expected);
    let entry = service.rooms.get(ROOM).unwrap();
    for (key, value) in &after.0 {
        let default = match &entry.param_descriptions[key] {
            GameParam::Range(range) => range.default,
            GameParam::Enum(item) => item.default as i32,
        };
        assert_eq!(default, *value);
    }
    let joined = join_later(&mut service);
    assert_eq!(joined["current_configs"], expected);
    assert_eq!(joined["param_descriptions"], after.1);
}

#[test]
fn empty_setting_patch_preserves_configuration() {
    let mut service = RoomService::default();
    join_member(&mut service, 1, "owner", ROOM, "owner-session");
    let before = snapshot(&service);
    let dispatch = common_request(
        &mut service,
        1,
        Routes::SETTING,
        json!({"current_configs": {}}),
    );
    assert!(has_response(&dispatch, Routes::SETTING, WsResponseCode::OK));
    assert_eq!(snapshot(&service), before);
}

#[test]
fn guest_cannot_commit_a_valid_setting_batch() {
    let mut service = RoomService::default();
    join_member(&mut service, 1, "owner", ROOM, "owner-session");
    join_member(&mut service, 2, "guest", ROOM, "guest-session");
    let before = snapshot(&service);
    let dispatch = common_request(
        &mut service,
        2,
        Routes::SETTING,
        json!({"current_configs": {"rounds": 3, "mode": 1}}),
    );
    assert!(has_response(
        &dispatch,
        Routes::SETTING,
        WsResponseCode::NO_PERMISSION,
    ));
    assert!(!has_event(&dispatch, WsCode::SETTING));
    assert_eq!(snapshot(&service), before);
}

#[test]
fn started_game_rejects_a_valid_setting_batch_without_changes() {
    let mut service = RoomService::default();
    join_member(&mut service, 1, "owner", ROOM, "owner-session");
    join_member(&mut service, 2, "guest", ROOM, "guest-session");
    let common = service.room_common_state(ROOM).unwrap();
    service.set_room_game_state(ROOM, Box::new(LockedGameState { common }));
    let before = snapshot(&service);
    let dispatch = common_request(
        &mut service,
        1,
        Routes::SETTING,
        json!({"current_configs": {"rounds": 3, "mode": 1}}),
    );
    assert!(has_response(
        &dispatch,
        Routes::SETTING,
        WsResponseCode::ERROR_FORMAT,
    ));
    assert!(!has_event(&dispatch, WsCode::SETTING));
    assert_eq!(snapshot(&service), before);
}
