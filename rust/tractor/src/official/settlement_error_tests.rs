#[path = "../../../common/tests/support/official_settlement.rs"]
mod support;

#[tokio::test]
async fn official_settlement_persistence_errors_reach_shutdown() {
    support::assert_adapter(share_type_public::GameId::TRACTOR, 4, |room, key| {
        super::settle_round(
            room,
            key,
            &[0, 2],
            3,
            share_type_public::TractorRank::THREE,
            None,
            1,
        );
    })
    .await;
}
