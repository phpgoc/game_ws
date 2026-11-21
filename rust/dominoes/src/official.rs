use crate::core::RoundResult;
use share_type_public::DominoesRule;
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
    match data::service::game_room::authorize(&session_id, GameId::DOMINOES).await {
        Ok(authorization) => ws_common::JoinAuthorization {
            can_create_room: authorization.can_create_room,
            can_join_existing_room: true,
            has_active_membership: authorization.has_active_membership,
            user_id: Some(authorization.user_id),
        },
        Err(error) => {
            ws_common::dlog!(
                ws_common::tracing::Level::WARN,
                "[dominoes][official] join authorization failed: {}",
                error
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
pub async fn authorize_start(identity: ws_common::OfficialStartIdentity) -> bool {
    use share_type_public::GameId;

    match data::service::cache::get_session(&identity.session_id).await {
        Ok(user) if user.id == identity.user_id => {
            match data::service::game_pay::has_active_membership(user.id, GameId::DOMINOES).await {
                Ok(active) => active,
                Err(error) => {
                    ws_common::dlog!(
                        ws_common::tracing::Level::WARN,
                        "[dominoes][official] start membership refresh failed: {}",
                        error
                    );
                    false
                }
            }
        }
        Ok(_) => false,
        Err(error) => {
            ws_common::dlog!(
                ws_common::tracing::Level::WARN,
                "[dominoes][official] start session validation failed: {}",
                error
            );
            false
        }
    }
}

#[cfg(feature = "official")]
pub fn create_match(room_service: &mut RoomService, room_key: &str) {
    use share_type_public::GameId;

    let user_ids_by_position = room_service.room_official_user_ids_by_position(room_key);
    room_service.spawn_room_official_match(
        room_key,
        move |_sessions, password| async move {
            let Some(user_ids) = official_match_users(&user_ids_by_position) else {
                ws_common::dlog!(
                    ws_common::tracing::Level::ERROR,
                    "[dominoes][official] skip match stats: missing authorized player identity"
                );
                return None;
            };

            let own_user_id = user_ids_by_position
                .get(&0)
                .copied()
                .or(user_ids.first().copied())?;
            match data::service::game_match::create(data::input::GameMatchCreateInput {
                own_user_id,
                game_id: GameId::DOMINOES,
                password,
                user_ids,
            })
            .await
            {
                Ok(created) => Some((created.game_match.id, user_ids_by_position)),
                Err(error) => {
                    ws_common::dlog!(
                        ws_common::tracing::Level::ERROR,
                        "[dominoes][official] create match stats failed: {}",
                        error
                    );
                    None
                }
            }
        },
        |game_match_id| async move {
            if let Err(error) = data::service::game_match::finish(game_match_id).await {
                ws_common::dlog!(
                    ws_common::tracing::Level::ERROR,
                    "official match cleanup failed: {}",
                    error
                );
            }
        },
    );
}

#[cfg(feature = "official")]
fn official_match_users(
    user_ids_by_position: &std::collections::HashMap<usize, i32>,
) -> Option<Vec<i32>> {
    if user_ids_by_position.is_empty() || user_ids_by_position.values().any(|user_id| *user_id <= 0)
    {
        return None;
    }
    let mut user_ids = user_ids_by_position.iter().collect::<Vec<_>>();
    user_ids.sort_unstable_by_key(|(position, _)| **position);
    Some(user_ids.into_iter().map(|(_, user_id)| *user_id).collect())
}

#[cfg(not(feature = "official"))]
pub fn create_match(_room_service: &mut RoomService, _room_key: &str) {}

#[cfg(feature = "official")]
fn player_scores_for_official_users<F>(
    result: &RoundResult,
    mut user_id_for_position: F,
) -> Vec<data::input::GameRoundDominoesPlayerScoreInput>
where
    F: FnMut(usize) -> Option<i32>,
{
    let mut score_changes = result.score_changes.iter().collect::<Vec<_>>();
    score_changes.sort_unstable_by_key(|(position, _)| **position);
    score_changes
        .into_iter()
        .filter_map(|(position, score)| {
            Some(data::input::GameRoundDominoesPlayerScoreInput {
                user_id: user_id_for_position(*position)?,
                score: i64::from((*score).max(0)),
                is_winner: *position == result.winner_position,
            })
        })
        .collect()
}

#[cfg(feature = "official")]
pub fn settle_round(
    room_service: &RoomService,
    room_key: &str,
    round: i32,
    rule: DominoesRule,
    result: &RoundResult,
) {
    let Some(official_match) = room_service.room_official_match(room_key) else {
        return;
    };
    let result = result.clone();
    official_match.spawn_settlement(move |official_match| async move {
        let Some(info) = official_match.wait().await else {
            return;
        };
        let game_match_id = info.id;
        let winner_user_id = info.user_id(result.winner_position);
        let player_scores =
            player_scores_for_official_users(&result, |position| info.user_id(position));
        if player_scores.is_empty() {
            return;
        }
        let blocked = result.blocked;
        let round_score = i64::from(result.round_score.max(0));

        if let Err(error) = data::service::game_round::dominoes_settlement(
            data::input::GameRoundDominoesSettleInput {
                game_match_id,
                round,
                winner_user_id,
                rule,
                blocked,
                round_score,
                player_scores,
            },
        )
        .await
        {
            ws_common::dlog!(
                ws_common::tracing::Level::ERROR,
                "[dominoes][official] round stats failed: {}",
                error
            );
        }
    });
}

#[cfg(not(feature = "official"))]
pub fn settle_round(
    _room_service: &RoomService,
    _room_key: &str,
    _round: i32,
    _rule: DominoesRule,
    _result: &RoundResult,
) {
}

#[cfg(all(test, feature = "official"))]
#[path = "official/tests.rs"]
mod tests;
