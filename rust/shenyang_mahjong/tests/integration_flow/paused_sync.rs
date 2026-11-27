use super::*;
use share_type_public::games::shenyang_mahjong::{
    ShenyangMahjongAction, ShenyangMahjongPhase, ShenyangMahjongRoutes,
};

async fn paused_snapshot(client: &mut Client, request_id: &str) -> Value {
    let route = ShenyangMahjongRoutes::SYNC_TABLE as i32;
    send_request(client, route, json!({ "request_id": request_id })).await;
    let snapshot = recv_until(client, "paused sync snapshot or rejection", |message| {
        message["route"] == route || message["data"]["sync_request_id"] == request_id
    })
    .await;
    assert_eq!(
        snapshot["code"],
        WsCode::TABLE_SNAPSHOT as i32,
        "sync should emit its private snapshot before acknowledging: {snapshot}"
    );
    assert_eq!(snapshot["data"]["sync_request_id"], request_id);
    assert_eq!(snapshot["data"]["paused"], true);
    let ack = recv_until(client, "paused sync acknowledgement", |message| {
        message["route"] == route
    })
    .await;
    assert_eq!(ack["code"], WsResponseCode::OK as i32);
    assert_eq!(ack["request_id"], request_id);
    assert_eq!(ack["data"]["request_id"], request_id);
    snapshot
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn paused_room_allows_private_sync_and_rejects_play_until_resume() {
    let service = "shenyang-mahjong-paused-sync-test";
    #[cfg(not(feature = "official"))]
    let (url, server) = start_test_server(service).await;
    #[cfg(feature = "official")]
    let (url, server) =
        start_test_server_with_handler(service, TestAiShenyangMahjongHandler::default()).await;
    let mut owner = connect_client(&url).await;
    let mut guest = connect_client(&url).await;
    let mut third = connect_client(&url).await;
    let mut fourth = connect_client(&url).await;
    let key = "paused-sync-room";
    for (client, name) in [
        (&mut owner, "owner"),
        (&mut guest, "guest"),
        (&mut third, "third"),
        (&mut fourth, "fourth"),
    ] {
        join(client, name, key).await;
    }
    send_request(&mut owner, Routes::START as i32, json!({})).await;
    let start = recv_until(&mut owner, "start response", |message| {
        message["route"] == Routes::START as i32
    })
    .await;
    assert_eq!(start["code"], WsResponseCode::OK as i32);

    let owner_deal = recv_until(&mut owner, "owner private hand", |message| {
        message["code"] == WsCode::DEAL as i32
    })
    .await;
    let guest_deal = recv_until(&mut guest, "guest private hand", |message| {
        message["code"] == WsCode::DEAL as i32
    })
    .await;
    assert_eq!(my_tiles(&owner_deal).len(), 14);
    assert_eq!(my_tiles(&guest_deal).len(), 13);

    send_request(&mut owner, Routes::PAUSE as i32, json!({})).await;
    let pause = recv_until(&mut owner, "pause response", |message| {
        message["route"] == Routes::PAUSE as i32
    })
    .await;
    assert_eq!(pause["code"], WsResponseCode::OK as i32);

    let before = paused_snapshot(&mut guest, "paused-1").await;
    assert_eq!(before["data"]["phase"], ShenyangMahjongPhase::Play as i32);
    assert_eq!(my_tiles(&before), my_tiles(&guest_deal));
    assert_eq!(
        before["data"]["event_context"]["stream_id"],
        guest_deal["data"]["event_context"]["stream_id"]
    );
    assert!(
        before["data"]["event_context"]["event_seq"]
            .as_u64()
            .unwrap()
            > guest_deal["data"]["event_context"]["event_seq"]
                .as_u64()
                .unwrap()
    );

    let tile = my_tiles(&owner_deal)[0];
    let discard = json!({
        "action": ShenyangMahjongAction::DISCARD as i32,
        "tiles": [tile],
        "target_tile": tile,
        "action_context": before["data"]["action_context"],
    });
    send_request(&mut owner, Routes::PLAY as i32, discard.clone()).await;
    let rejected = recv_until(&mut owner, "paused discard rejection", |message| {
        assert_ne!(
            message["data"]["sync_request_id"], "paused-1",
            "guest sync must stay private"
        );
        message["route"] == Routes::PLAY as i32
    })
    .await;
    assert_eq!(rejected["code"], WsResponseCode::NO_PERMISSION as i32);

    let after = paused_snapshot(&mut guest, "paused-2").await;
    assert_eq!(
        after["data"]["action_context"],
        before["data"]["action_context"]
    );
    assert_eq!(
        after["data"]["turn_countdown"],
        before["data"]["turn_countdown"]
    );
    assert_eq!(after["data"]["players"], before["data"]["players"]);
    assert_eq!(my_tiles(&after), my_tiles(&guest_deal));
    assert_eq!(
        after["data"]["event_context"]["event_seq"]
            .as_u64()
            .unwrap(),
        before["data"]["event_context"]["event_seq"]
            .as_u64()
            .unwrap()
            + 1
    );

    send_request(&mut owner, Routes::RESUME as i32, json!({})).await;
    let resumed = recv_until(&mut owner, "resume response", |message| {
        message["route"] == Routes::RESUME as i32
    })
    .await;
    assert_eq!(resumed["code"], WsResponseCode::OK as i32);
    send_request(&mut owner, Routes::PLAY as i32, discard).await;
    let accepted = recv_until(&mut owner, "resumed discard response", |message| {
        message["route"] == Routes::PLAY as i32
    })
    .await;
    assert_eq!(accepted["code"], WsResponseCode::OK as i32);
    server.abort();
}
