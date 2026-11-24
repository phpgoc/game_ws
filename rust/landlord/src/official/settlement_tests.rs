use super::*;
use share_type_public::{GameId, Routes};
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio::sync::oneshot;
use ws_common::ClientRequest;

const ROOM: &str = "official-settlement-order";

fn room() -> RoomService {
    let mut room = RoomService::default();
    for session in 1..=3 {
        room.handle_common_request(
            session,
            &ClientRequest {
                route: Routes::JOIN as i32,
                data: serde_json::json!({
                    "name": format!("p{session}"),
                    "password": ROOM,
                    "game_id": GameId::LANDLORD as i32,
                    "session_id": format!("fixture-{session}"),
                }),
            },
            GameId::LANDLORD,
            crate::game_setting::build_landlord_settings,
        )
        .unwrap();
    }
    room
}

fn result() -> RoundSettlement {
    RoundSettlement {
        landlord_position: Some(1),
        landlord_win: false,
        score: 8,
        round: 4,
    }
}

fn old_users() -> HashMap<usize, i32> {
    HashMap::from([(0, 111), (1, 222), (2, 333)])
}

fn assert_original(input: data::input::GameRoundLandlordSettleInput) {
    assert_eq!(input.game_match_id, 101);
    assert_eq!(input.landlord_user_id, 222);
    assert_eq!(input.round, 4);
    assert_eq!(input.score, 8);
    assert!(!input.landlord_win);
}

#[tokio::test]
async fn accepted_settlement_keeps_original_match_after_room_replacement() {
    let mut room = room();
    let original_common = room.room_common_state(ROOM).unwrap();
    room.set_room_official_match(ROOM, 101, old_users());
    let (sent, mut received) = oneshot::channel();
    assert!(settle_with(
        &room,
        ROOM,
        &original_common,
        result(),
        |input| async move {
            sent.send(input).unwrap();
        }
    ));
    // 当前线程尚未让出；持久化回调不能在提交调用栈内执行。
    assert!(matches!(
        received.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    let replacement = room.reset_room_common_state_for_new_game(ROOM).unwrap();
    room.set_room_official_match(ROOM, 202, HashMap::from([(1, 999)]));
    assert_original(
        tokio::time::timeout(Duration::from_secs(2), received)
            .await
            .unwrap()
            .unwrap(),
    );
    assert_eq!(room.room_official_match_id(ROOM), Some(202));
    assert!(Arc::ptr_eq(
        &room.room_common_state(ROOM).unwrap(),
        &replacement
    ));
}

#[tokio::test]
async fn delayed_match_creation_cannot_redirect_accepted_settlement_to_new_room() {
    let mut room = room();
    let original_common = room.room_common_state(ROOM).unwrap();
    let (create, ready) = oneshot::channel();
    room.spawn_room_official_match(
        ROOM,
        |_, _| async move {
            ready.await.unwrap();
            Some((101, old_users()))
        },
        |_| async {},
    );
    let old_match = room.room_official_match(ROOM).unwrap();
    assert!(old_match.get().is_none());
    let (sent, mut received) = oneshot::channel();
    assert!(settle_with(
        &room,
        ROOM,
        &original_common,
        result(),
        |input| async move {
            sent.send(input).unwrap();
        }
    ));
    let replacement = room.reset_room_common_state_for_new_game(ROOM).unwrap();
    room.set_room_official_match(ROOM, 202, HashMap::from([(1, 999)]));
    tokio::task::yield_now().await;
    assert!(matches!(
        received.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    create.send(()).unwrap();
    assert_original(
        tokio::time::timeout(Duration::from_secs(2), received)
            .await
            .unwrap()
            .unwrap(),
    );
    assert_eq!(room.room_official_match_id(ROOM), Some(202));
    assert!(Arc::ptr_eq(
        &room.room_common_state(ROOM).unwrap(),
        &replacement
    ));
    old_match.finish();
}

#[tokio::test]
async fn stale_room_result_is_rejected_before_scheduling_persistence() {
    let mut room = room();
    let original_common = room.room_common_state(ROOM).unwrap();
    room.set_room_official_match(ROOM, 101, old_users());
    let replacement = room.reset_room_common_state_for_new_game(ROOM).unwrap();
    room.set_room_official_match(ROOM, 202, HashMap::from([(1, 999)]));
    let (sent, received) = oneshot::channel::<data::input::GameRoundLandlordSettleInput>();
    assert!(!settle_with(
        &room,
        ROOM,
        &original_common,
        result(),
        |input| async move {
            sent.send(input).unwrap();
        }
    ));
    assert!(received.await.is_err());
    assert_eq!(room.room_official_match_id(ROOM), Some(202));
    assert!(Arc::ptr_eq(
        &room.room_common_state(ROOM).unwrap(),
        &replacement
    ));
}
