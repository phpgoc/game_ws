#[path = "../../../common/tests/support/official_settlement.rs"]
mod support;

#[tokio::test]
async fn official_settlement_persistence_errors_reach_shutdown() {
    support::assert_adapter(
        share_type_public::GameId::SHENYANG_MAHJONG,
        4,
        |room, key| {
            let mut state = crate::game_state::ShenyangMahjongLoopState::new(
                room.room_common_state(key).unwrap(),
            );
            state.deal_new_round();
            state.enter_settlement(Vec::new(), None, None, false);
            super::settle_round(room, key, &state, &std::collections::HashMap::new());
        },
    )
    .await;
}
