#[path = "../../../common/tests/support/official_settlement.rs"]
mod support;

#[tokio::test]
async fn official_settlement_persistence_errors_reach_shutdown() {
    support::assert_adapter(share_type_public::GameId::LANDLORD, 3, |room, key| {
        let common = room.room_common_state(key).unwrap();
        super::settle_round(room, key, &common, Some(0), true, 3, 1);
    })
    .await;
}
