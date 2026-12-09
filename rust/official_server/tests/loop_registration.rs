#![cfg(not(feature = "official"))]

use std::{collections::HashMap, sync::Arc, time::Duration};

use serde_json::json;
use share_type_public::{Routes, WsResponseCode};
use tokio::{sync::Mutex, time::timeout};
use ws_common::{
    ClientRequest, Dispatch, GameHandler, OutboundPayload, RequestResponse, RoomService,
};

fn games() -> Vec<Box<dyn GameHandler>> {
    vec![
        Box::new(landlord::game::LandlordGameHandler::default()),
        Box::new(shenyang_mahjong::game::ShenyangMahjongGameHandler::default()),
        Box::new(tractor::game::TractorGameHandler::default()),
        Box::new(upgrade::game::UpgradeGameHandler::default()),
        Box::new(dominoes::game::DominoesGameHandler::default()),
        Box::new(who_is_landlord::WhoIsLandlordHandler::default()),
        Box::new(niangniang::NiangniangHandler::default()),
    ]
}

fn has_response(dispatch: &Dispatch, route: Routes, code: WsResponseCode) -> bool {
    dispatch
        .messages
        .iter()
        .any(|delivery| match &delivery.payload {
            OutboundPayload::Response(RequestResponse::WithoutData(response)) => {
                response.route == route as i32 && response.code as i32 == code as i32
            }
            OutboundPayload::Response(RequestResponse::WithData(response)) => {
                response.route == route as i32 && response.code as i32 == code as i32
            }
            _ => false,
        })
}

#[tokio::test]
async fn every_official_game_releases_an_unstarted_loop_after_its_room_is_replaced() {
    for mut handler in games() {
        let game = handler.game_id();
        let service = Arc::new(Mutex::new(RoomService::with_ai_players_enabled(false)));
        let senders = Arc::new(Mutex::new(HashMap::new()));
        handler.set_context(senders, service.clone());
        // 在同一次 poll 内开局再换局；后台任务尚无机会运行，不能依赖循环体清理。
        let (old, replacement) = {
            let mut room = service.lock().await;
            let players = handler.build_room_settings().0.min_players;
            for position in 0..players {
                let session = position as u64 + 1;
                let request = ClientRequest {
                    route: Routes::JOIN as i32,
                    data: json!({"name":format!("p{position}"), "password":"room", "game_id":game}),
                };
                let mut joined = room
                    .handle_common_request(session, &request, game, || {
                        handler.build_room_settings()
                    })
                    .unwrap();
                handler.after_common_request(&mut room, session, &request, &mut joined);
                assert!(
                    has_response(&joined, Routes::JOIN, WsResponseCode::JOINED),
                    "{game:?}"
                );
            }
            let dispatch = handler.handle_game_request(
                &mut room,
                1,
                ClientRequest {
                    route: Routes::START as i32,
                    data: json!({}),
                },
            );
            assert!(
                has_response(&dispatch, Routes::START, WsResponseCode::OK),
                "{game:?}: {dispatch:?}"
            );
            let old = Arc::downgrade(&room.room_common_state("room").unwrap());
            let replacement = room.reset_room_common_state_for_new_game("room").unwrap();
            (old, replacement)
        };
        timeout(Duration::from_secs(3), async {
            while old.upgrade().is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{game:?}: stale loop retained its old room state"));
        let room = service.lock().await;
        assert!(room.room_exists("room"));
        assert!(Arc::ptr_eq(
            &room.room_common_state("room").unwrap(),
            &replacement
        ));
        assert!(!replacement.lock().unwrap().stop_requested());
    }
}
