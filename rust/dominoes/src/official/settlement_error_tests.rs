#[path = "../../../common/tests/support/official_settlement.rs"]
mod support;

#[tokio::test]
async fn official_settlement_persistence_errors_reach_shutdown() {
    support::assert_adapter(share_type_public::GameId::DOMINOES, 3, |room, key| {
        let scores = std::collections::HashMap::from([(0, 5), (1, 0), (2, 0)]);
        let result = crate::core::RoundResult {
            winner_position: 0,
            blocked: false,
            round_score: 5,
            scores: scores.clone(),
            score_changes: scores,
            remaining_hands: Default::default(),
            game_over: false,
            winner_positions: Vec::new(),
        };
        super::settle_round(
            room,
            key,
            1,
            share_type_public::DominoesRule::Simple,
            &result,
        );
    })
    .await;
}
