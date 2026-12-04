#[path = "../../../common/tests/support/official_settlement.rs"]
mod support;

#[tokio::test]
async fn official_settlement_persistence_errors_reach_shutdown() {
    support::assert_adapter(
        share_type_public::GameId::WHO_IS_LANDLORD,
        3,
        |room, key| {
            let mut state = crate::core::Room::new(
                "adapter".into(),
                std::array::from_fn(|p| format!("player-{p}")),
                &mut rand::rng(),
            )
            .state_for(0);
            state.landlord_position = Some(0);
            state.scores = vec![2, -1, -1];
            state.phase = share_type_public::games::who_is_landlord::WhoIsLandlordPhase::SETTLEMENT;
            super::settle_round(room, key, &state);
        },
    )
    .await;
}
