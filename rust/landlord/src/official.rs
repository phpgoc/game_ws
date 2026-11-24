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
    match data::service::game_room::authorize(&session_id, GameId::LANDLORD).await {
        Ok(authorization) => ws_common::JoinAuthorization {
            can_create_room: authorization.can_create_room,
            can_join_existing_room: true,
            has_active_membership: authorization.has_active_membership,
            user_id: Some(authorization.user_id),
        },
        Err(err) => {
            ws_common::dlog!(
                ws_common::tracing::Level::WARN,
                "[landlord][official] join authorization failed: {}",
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
                        "[landlord][official] skip match stats: invalid session at position {}: {}",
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
            game_id: GameId::LANDLORD,
            password,
            user_ids,
        })
        .await
        {
            Ok(created) => Some((created.game_match.id, user_ids_by_position)),
            Err(err) => {
                ws_common::dlog!(
                    ws_common::tracing::Level::ERROR,
                    "[landlord][official] create match stats failed: {}",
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
pub fn settle_round(
    room_service: &RoomService,
    room_key: &str,
    expected_common: &std::sync::Arc<std::sync::Mutex<ws_common::CommonGameState>>,
    landlord_position: Option<usize>,
    landlord_win: bool,
    score: u32,
    round: i32,
) {
    settle_with(
        room_service,
        room_key,
        expected_common,
        RoundSettlement {
            landlord_position,
            landlord_win,
            score,
            round,
        },
        |input| async move {
            if let Err(err) = data::service::game_round::landlord_settlement(input).await {
                ws_common::dlog!(
                    ws_common::tracing::Level::ERROR,
                    "[landlord][official] round stats failed: {}",
                    err
                );
            }
        },
    );
}

#[cfg(feature = "official")]
struct RoundSettlement {
    landlord_position: Option<usize>,
    landlord_win: bool,
    score: u32,
    round: i32,
}

#[cfg(feature = "official")]
fn settle_with<Fut>(
    room: &RoomService,
    room_key: &str,
    expected_common: &std::sync::Arc<std::sync::Mutex<ws_common::CommonGameState>>,
    result: RoundSettlement,
    persist: impl FnOnce(data::input::GameRoundLandlordSettleInput) -> Fut + Send + 'static,
) -> bool
where
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let Some(current_common) = room.room_common_state(room_key) else {
        return false;
    };
    if !std::sync::Arc::ptr_eq(&current_common, expected_common) {
        return false;
    }
    let (Some(official_match), Some(landlord_position)) =
        (room.room_official_match(room_key), result.landlord_position)
    else {
        return false;
    };

    official_match.spawn_settlement(move |official_match| async move {
        let Some(info) = official_match.wait().await else {
            return;
        };
        let game_match_id = info.id;
        let landlord_user_id = info.user_id(landlord_position).unwrap_or(0);
        persist(data::input::GameRoundLandlordSettleInput {
            round: result.round,
            game_match_id,
            landlord_user_id,
            landlord_win: result.landlord_win,
            score: i64::from(result.score.max(1)),
        })
        .await;
    })
}

#[cfg(not(feature = "official"))]
pub fn settle_round(
    _room_service: &RoomService,
    _room_key: &str,
    _expected_common: &std::sync::Arc<std::sync::Mutex<ws_common::CommonGameState>>,
    _landlord_position: Option<usize>,
    _landlord_win: bool,
    _score: u32,
    _round: i32,
) {
}

#[cfg(all(test, feature = "official"))]
#[path = "official/settlement_tests.rs"]
mod settlement_tests;
