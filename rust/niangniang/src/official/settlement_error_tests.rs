#[path = "../../../common/tests/support/official_settlement.rs"]
mod support;

#[tokio::test]
async fn official_settlement_persistence_errors_reach_shutdown() {
    for count in [4, 6] {
        support::assert_adapter(share_type_public::GameId::NIANGNIANG, count, |room, key| {
            let mut state = crate::core::Room::new(
                "adapter".into(),
                (0..count).map(|p| format!("player-{p}")),
                3,
                &mut rand::rng(),
            )
            .state_for(0);
            state.match_winner = Some(0);
            state.phase = share_type_public::games::niangniang::NiangniangPhase::MATCH_OVER;
            super::settle_round(room, key, &state);
        })
        .await;
    }
}
