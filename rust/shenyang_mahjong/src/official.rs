use std::collections::HashMap;

#[cfg(feature = "official")]
use share_type_public::games::shenyang_mahjong::WsShenyangMahjongScoreChange;
use ws_common::RoomService;

#[cfg(feature = "official")]
pub async fn authorize_join(session_id: String) -> ws_common::JoinAuthorization {
    use share_type_public::GameId;

    if session_id.is_empty() {
        return ws_common::JoinAuthorization {
            can_create_room: false,
            can_join_existing_room: false,
            has_active_membership: false,
            user_id: None,
        };
    }
    match data::service::game_room::authorize(&session_id, GameId::SHENYANG_MAHJONG).await {
        Ok(authorization) => ws_common::JoinAuthorization {
            can_create_room: authorization.can_create_room,
            can_join_existing_room: true,
            has_active_membership: authorization.has_active_membership,
            user_id: Some(authorization.user_id),
        },
        Err(err) => {
            ws_common::dlog!(
                ws_common::tracing::Level::WARN,
                "[shenyang_mahjong][official] join authorization failed: {}",
                err
            );
            ws_common::JoinAuthorization {
                can_create_room: false,
                can_join_existing_room: false,
                has_active_membership: false,
                user_id: None,
            }
        }
    }
}

#[cfg(feature = "official")]
use crate::game::{
    settlement_from_position, settlement_is_reverse_win, settlement_score_changes_for_state,
    winner_pattern_with_context,
};
#[cfg(feature = "official")]
use crate::game_state::SettlementState;
use crate::game_state::ShenyangMahjongLoopState;
#[cfg(feature = "official")]
use crate::rules::ShenyangMahjongWinContext;

#[cfg(feature = "official")]
pub fn create_match(room_service: &mut RoomService, room_key: &str) {
    use std::collections::HashMap;

    use share_type_public::GameId;

    room_service.spawn_room_official_match(room_key, move |sessions, password| async move {
        let mut user_ids = Vec::with_capacity(sessions.len());
        let mut user_ids_by_position = HashMap::new();
        for player in sessions {
            match data::service::cache::get_session(&player.session_id).await {
                Ok(user) => {
                    user_ids.push(user.id);
                    user_ids_by_position.insert(player.position, user.id);
                }
                Err(err) => {
                    ws_common::dlog!(
                        ws_common::tracing::Level::WARN,
                        "[shenyang_mahjong][official] skip match stats: invalid session at position {}: {}",
                        player.position,
                        err
                    );
                    return None;
                }
            }
        }

        let own_user_id = user_ids_by_position
            .get(&0)
            .copied()
            .or(user_ids.first().copied())?;

        match data::service::game_match::create(data::input::GameMatchCreateInput {
            own_user_id,
            game_id: GameId::SHENYANG_MAHJONG,
            password,
            user_ids,
        })
        .await
        {
            Ok(created) => Some((created.game_match.id, user_ids_by_position)),
            Err(err) => {
                ws_common::dlog!(
                    ws_common::tracing::Level::ERROR,
                    "[shenyang_mahjong][official] create match stats failed: {}",
                    err
                );
                None
            }
        }
    }, |game_match_id| async move {
        if let Err(error) = data::service::game_match::finish(game_match_id).await {
            ws_common::dlog!(ws_common::tracing::Level::ERROR, "official match cleanup failed: {}", error);
        }
    });
}

#[cfg(not(feature = "official"))]
pub fn create_match(_room_service: &mut RoomService, _room_key: &str) {}

#[cfg(feature = "official")]
fn official_discard_context_for_settlement(
    state: &ShenyangMahjongLoopState,
    settlement: &SettlementState,
    has_effective_winner: bool,
) -> (Option<usize>, bool) {
    if !has_effective_winner {
        return (None, false);
    }
    (
        settlement_from_position(settlement),
        settlement_is_reverse_win(state, settlement),
    )
}

#[cfg(feature = "official")]
pub fn settle_round(
    room_service: &RoomService,
    room_key: &str,
    state: &ShenyangMahjongLoopState,
    configs: &HashMap<String, i32>,
) {
    let Some(settlement) = state.settlement.as_ref() else {
        return;
    };
    let Some(official_match) = room_service.room_official_match(room_key) else {
        return;
    };

    let players = state.players_snapshot();
    let round = state.settlement_round();
    let positions = players.keys().copied().collect::<Vec<_>>();
    let score_changes = settlement_score_changes_for_state(state, &positions, settlement, configs);
    let context = ShenyangMahjongWinContext::from_configs(configs);
    let winner_scores_by_position =
        winner_scores_for_settlement(state, settlement, &score_changes, context, |position| {
            Some(position as i32)
        });
    let has_winner = !settlement.unique_winner_positions().is_empty();
    let (from_position, is_reverse_win) =
        official_discard_context_for_settlement(state, settlement, has_winner);

    official_match.spawn_settlement(move |official_match| async move {
        let Some(info) = official_match.wait().await else {
            return;
        };
        let game_match_id = info.id;
        let winner_scores = winner_scores_by_position
            .into_iter()
            .filter_map(|mut score| {
                score.winner_user_id = info.user_id(score.winner_user_id as usize)?;
                Some(score)
            })
            .collect();
        let player_scores =
            player_scores_for_official_users(&score_changes, |position| info.user_id(position));
        // None 只表示自摸/流局；AI 点炮使用 0 保留“荣和”来源。
        let discarder_user_id = from_position.map(|position| info.user_id(position).unwrap_or(0));
        if let Err(err) = data::service::game_round::shenyang_mahjong_settlement(
            data::input::GameRoundShenyangMahjongSettleInput {
                round,
                game_match_id,
                is_draw: !has_winner,
                discarder_user_id,
                is_reverse_win,
                winner_scores,
                player_scores,
            },
        )
        .await
        {
            ws_common::dlog!(
                ws_common::tracing::Level::ERROR,
                "[shenyang_mahjong][official] round stats failed: {}",
                err
            );
        }
    });
}

#[cfg(feature = "official")]
fn player_scores_for_official_users<F>(
    score_changes: &[WsShenyangMahjongScoreChange],
    mut user_id_for_position: F,
) -> Vec<data::input::GameRoundShenyangMahjongPlayerScoreInput>
where
    F: FnMut(usize) -> Option<i32>,
{
    score_changes
        .iter()
        .filter_map(|change| {
            let position = usize::try_from(change.position).ok()?;
            Some(data::input::GameRoundShenyangMahjongPlayerScoreInput {
                user_id: user_id_for_position(position)?,
                score: i64::from(change.score),
            })
        })
        .collect()
}

#[cfg(not(feature = "official"))]
pub fn settle_round(
    _room_service: &RoomService,
    _room_key: &str,
    _state: &ShenyangMahjongLoopState,
    _configs: &HashMap<String, i32>,
) {
}

#[cfg(feature = "official")]
fn winner_pattern_for_position(
    state: &ShenyangMahjongLoopState,
    settlement: &SettlementState,
    position: usize,
    context: ShenyangMahjongWinContext,
) -> data::payload::ShenyangMahjongRoundWinPattern {
    let mut hand_tiles = state.hands.get(&position).cloned().unwrap_or_default();
    if !settlement.is_self_draw
        && let Some(tile) = settlement.win_tile
    {
        hand_tiles.push(tile);
        hand_tiles.sort_unstable();
    }
    let melds = state.melds.get(&position).map(Vec::as_slice).unwrap_or(&[]);
    match winner_pattern_with_context(&hand_tiles, melds, context) {
        share_type_public::games::shenyang_mahjong::ShenyangMahjongWinPattern::Standard => {
            data::payload::ShenyangMahjongRoundWinPattern::Standard
        }
        share_type_public::games::shenyang_mahjong::ShenyangMahjongWinPattern::PiaoHu => {
            data::payload::ShenyangMahjongRoundWinPattern::PiaoHu
        }
        share_type_public::games::shenyang_mahjong::ShenyangMahjongWinPattern::SevenPairs => {
            data::payload::ShenyangMahjongRoundWinPattern::SevenPairs
        }
        share_type_public::games::shenyang_mahjong::ShenyangMahjongWinPattern::PureOneSuit => {
            data::payload::ShenyangMahjongRoundWinPattern::PureOneSuit
        }
    }
}

#[allow(dead_code)]
fn winner_score_from_changes(
    score_changes: &[share_type_public::games::shenyang_mahjong::WsShenyangMahjongScoreChange],
    winner_position: usize,
) -> i64 {
    score_changes
        .iter()
        .find(|change| change.position == winner_position as i32)
        .map(|change| i64::from(change.score.max(0)))
        .unwrap_or(0)
}

#[cfg(feature = "official")]
fn winner_scores_for_settlement<F>(
    state: &ShenyangMahjongLoopState,
    settlement: &SettlementState,
    score_changes: &[WsShenyangMahjongScoreChange],
    context: ShenyangMahjongWinContext,
    mut user_id_for_position: F,
) -> Vec<data::input::GameRoundShenyangMahjongWinnerScoreInput>
where
    F: FnMut(usize) -> Option<i32>,
{
    let mut winner_scores = Vec::new();
    for position in settlement.unique_winner_positions() {
        let score = winner_score_from_changes(score_changes, position);
        if score <= 0 {
            continue;
        }
        if let Some(winner_user_id) = user_id_for_position(position) {
            winner_scores.push(data::input::GameRoundShenyangMahjongWinnerScoreInput {
                winner_user_id,
                score,
                pattern: winner_pattern_for_position(state, settlement, position, context),
            });
        }
    }
    winner_scores
}

#[cfg(all(test, feature = "official"))]
mod score_tests;

#[cfg(test)]
mod tests {
    #[cfg(feature = "official")]
    use std::{
        collections::HashMap,
        sync::{Arc, Mutex},
    };

    #[cfg(feature = "official")]
    use crate::game_state::{SettlementState, ShenyangMahjongLoopState, build_meld};
    #[cfg(feature = "official")]
    use crate::rules::ShenyangMahjongWinContext;

    #[cfg(feature = "official")]
    use share_type_public::games::shenyang_mahjong::ShenyangMahjongMeldKind;
    use share_type_public::games::shenyang_mahjong::WsShenyangMahjongScoreChange;
    #[cfg(feature = "official")]
    use ws_common::CommonGameState;

    use super::winner_score_from_changes;
    #[cfg(feature = "official")]
    use super::{
        official_discard_context_for_settlement, winner_pattern_for_position,
        winner_scores_for_settlement,
    };

    #[cfg(feature = "official")]
    #[test]
    fn official_records_configured_closed_sequence_dragon_pair_win_as_standard() {
        let mut state = state_with_players();
        state
            .hands
            .insert(1, vec![1, 2, 3, 4, 5, 6, 11, 12, 13, 21, 22, 23, 35, 35]);
        state.enter_settlement(vec![1], None, None, true);
        let settlement = state.settlement.as_ref().expect("settlement");
        let configs = HashMap::from([("allow_first_chi".to_owned(), 0)]);
        let score_changes = crate::game::settlement_score_changes_for_state(
            &state,
            &[0, 1, 2, 3],
            settlement,
            &configs,
        );

        let winner_scores = winner_scores_for_settlement(
            &state,
            settlement,
            &score_changes,
            ShenyangMahjongWinContext::from_configs(&configs),
            |position| Some(position as i32 + 10),
        );

        assert_eq!(winner_scores.len(), 1);
        assert_eq!(winner_scores[0].winner_user_id, 11);
        assert!(winner_scores[0].score > 0);
        assert_eq!(
            winner_scores[0].pattern,
            data::payload::ShenyangMahjongRoundWinPattern::Standard
        );
    }

    #[cfg(feature = "official")]
    #[test]
    fn official_reverse_win_requires_open_peng_source_and_discard_context() {
        let state_without_source = state_with_players();
        let mut state_with_source = state_with_players();
        state_with_source.melds.insert(
            0,
            vec![build_meld(
                ShenyangMahjongMeldKind::PENG,
                vec![5, 5, 5],
                Some(2),
            )],
        );
        let valid_reverse_win = SettlementState {
            winner_positions: vec![1],
            from_position: Some(0),
            win_tile: Some(5),
            is_self_draw: false,
            is_reverse_win: true,
            is_gang_draw: false,
            is_haidilao: false,
        };
        let invalid_self_draw_flag = SettlementState {
            winner_positions: vec![1],
            from_position: Some(0),
            win_tile: Some(5),
            is_self_draw: true,
            is_reverse_win: true,
            is_gang_draw: false,
            is_haidilao: false,
        };
        let draw_with_reverse_context = SettlementState {
            winner_positions: Vec::new(),
            from_position: Some(0),
            win_tile: Some(5),
            is_self_draw: false,
            is_reverse_win: true,
            is_gang_draw: false,
            is_haidilao: false,
        };

        assert_eq!(
            official_discard_context_for_settlement(
                &state_without_source,
                &valid_reverse_win,
                true,
            ),
            (Some(0), false)
        );
        assert_eq!(
            official_discard_context_for_settlement(&state_with_source, &valid_reverse_win, true),
            (Some(0), true)
        );
        assert_eq!(
            official_discard_context_for_settlement(
                &state_with_source,
                &invalid_self_draw_flag,
                true,
            ),
            (None, false)
        );
        assert_eq!(
            official_discard_context_for_settlement(
                &state_with_source,
                &draw_with_reverse_context,
                false,
            ),
            (None, false)
        );
    }

    #[cfg(feature = "official")]
    #[test]
    fn official_winner_scores_deduplicate_restored_winners() {
        let state = state_with_players();
        let settlement = SettlementState {
            winner_positions: vec![1, 1],
            from_position: None,
            win_tile: Some(9),
            is_self_draw: true,
            is_reverse_win: false,
            is_gang_draw: false,
            is_haidilao: false,
        };
        let score_changes = vec![WsShenyangMahjongScoreChange {
            position: 1,
            score: 15,
        }];

        let winner_scores = winner_scores_for_settlement(
            &state,
            &settlement,
            &score_changes,
            ShenyangMahjongWinContext::new(),
            |position| Some(position as i32 + 10),
        );

        assert_eq!(winner_scores.len(), 1);
        assert_eq!(winner_scores[0].winner_user_id, 11);
        assert_eq!(winner_scores[0].score, 15);
    }

    #[cfg(feature = "official")]
    #[test]
    fn official_winner_scores_skip_zero_score_winners() {
        let state = state_with_players();
        let settlement = SettlementState {
            winner_positions: vec![0, 1],
            from_position: Some(2),
            win_tile: Some(9),
            is_self_draw: false,
            is_reverse_win: false,
            is_gang_draw: false,
            is_haidilao: false,
        };
        let score_changes = vec![
            WsShenyangMahjongScoreChange {
                position: 0,
                score: 0,
            },
            WsShenyangMahjongScoreChange {
                position: 1,
                score: 5,
            },
            WsShenyangMahjongScoreChange {
                position: 2,
                score: -5,
            },
        ];

        let winner_scores = winner_scores_for_settlement(
            &state,
            &settlement,
            &score_changes,
            ShenyangMahjongWinContext::new(),
            |position| Some(position as i32 + 10),
        );

        assert_eq!(winner_scores.len(), 1);
        assert_eq!(winner_scores[0].winner_user_id, 11);
        assert_eq!(winner_scores[0].score, 5);
    }

    #[cfg(feature = "official")]
    fn state_with_players() -> ShenyangMahjongLoopState {
        let base = Arc::new(Mutex::new(CommonGameState::default()));
        {
            let mut common = base.lock().unwrap();
            for position in 0..4 {
                common.add_player(position, position as u64 + 1, &format!("P{}", position));
            }
        }
        ShenyangMahjongLoopState::new(base)
    }

    #[cfg(feature = "official")]
    #[test]
    fn winner_pattern_reuses_settlement_patterns_for_official_stats() {
        let mut seven_pairs_state = state_with_players();
        seven_pairs_state
            .hands
            .insert(1, vec![1, 1, 2, 2, 11, 11, 12, 12, 21, 21, 22, 22, 35]);
        seven_pairs_state.enter_settlement_with_reverse_win(SettlementState::new(
            vec![1],
            Some(0),
            Some(35),
            false,
            false,
            false,
            false,
        ));
        let seven_pairs_settlement = seven_pairs_state.settlement.as_ref().expect("settlement");

        assert_eq!(
            winner_pattern_for_position(
                &seven_pairs_state,
                seven_pairs_settlement,
                1,
                ShenyangMahjongWinContext::new()
            ),
            data::payload::ShenyangMahjongRoundWinPattern::SevenPairs
        );

        let mut piao_state = state_with_players();
        piao_state.hands.insert(2, vec![35, 35]);
        piao_state.melds.insert(
            2,
            vec![
                build_meld(ShenyangMahjongMeldKind::PENG, vec![1, 1, 1], Some(0)),
                build_meld(ShenyangMahjongMeldKind::PENG, vec![11, 11, 11], Some(1)),
                build_meld(ShenyangMahjongMeldKind::PENG, vec![21, 21, 21], Some(3)),
                build_meld(ShenyangMahjongMeldKind::PENG, vec![31, 31, 31], Some(0)),
            ],
        );
        piao_state.enter_settlement_with_reverse_win(SettlementState::new(
            vec![2],
            None,
            Some(35),
            true,
            false,
            false,
            false,
        ));
        let piao_settlement = piao_state.settlement.as_ref().expect("settlement");

        assert_eq!(
            winner_pattern_for_position(
                &piao_state,
                piao_settlement,
                2,
                ShenyangMahjongWinContext::new()
            ),
            data::payload::ShenyangMahjongRoundWinPattern::PiaoHu
        );
    }

    #[cfg(feature = "official")]
    #[test]
    fn winner_pattern_uses_shenyang_rules_for_closed_pure_one_suit() {
        let mut state = state_with_players();
        state
            .hands
            .insert(1, vec![1, 2, 3, 2, 3, 4, 4, 5, 6, 7, 7, 7, 9]);
        state.enter_settlement_with_reverse_win(SettlementState::new(
            vec![1],
            Some(0),
            Some(9),
            false,
            false,
            false,
            false,
        ));
        let settlement = state.settlement.as_ref().expect("settlement");

        assert_eq!(
            winner_pattern_for_position(&state, settlement, 1, ShenyangMahjongWinContext::new()),
            data::payload::ShenyangMahjongRoundWinPattern::PureOneSuit
        );
        assert_eq!(
            winner_pattern_for_position(&state, settlement, 1, ShenyangMahjongWinContext::new()),
            data::payload::ShenyangMahjongRoundWinPattern::PureOneSuit
        );
    }

    #[test]
    fn winner_score_clamps_non_positive_changes_to_zero() {
        let score_changes = vec![
            WsShenyangMahjongScoreChange {
                position: 0,
                score: -3,
            },
            WsShenyangMahjongScoreChange {
                position: 1,
                score: 0,
            },
        ];

        assert_eq!(winner_score_from_changes(&score_changes, 0), 0);
        assert_eq!(winner_score_from_changes(&score_changes, 1), 0);
        assert_eq!(winner_score_from_changes(&score_changes, 2), 0);
    }

    #[test]
    fn winner_score_uses_actual_positive_score_change() {
        let score_changes = vec![
            WsShenyangMahjongScoreChange {
                position: 0,
                score: 0,
            },
            WsShenyangMahjongScoreChange {
                position: 1,
                score: 32,
            },
            WsShenyangMahjongScoreChange {
                position: 2,
                score: -32,
            },
        ];

        assert_eq!(winner_score_from_changes(&score_changes, 1), 32);
    }
}
