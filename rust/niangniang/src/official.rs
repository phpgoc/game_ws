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
    match data::service::game_room::authorize(&session_id, GameId::NIANGNIANG).await {
        Ok(authorization) => ws_common::JoinAuthorization {
            can_create_room: authorization.can_create_room,
            can_join_existing_room: true,
            has_active_membership: authorization.has_active_membership,
            user_id: Some(authorization.user_id),
        },
        Err(error) => {
            ws_common::dlog!(
                ws_common::tracing::Level::WARN,
                "[niangniang][official] join authorization failed: {}",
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
pub fn create_match(room_service: &mut RoomService, room_key: &str) {
    use share_type_public::GameId;

    room_service.spawn_room_official_match_for_players(
        room_key,
        |own_user_id, user_ids, password| async move {
            data::service::game_match::create(data::input::GameMatchCreateInput {
                own_user_id,
                game_id: GameId::NIANGNIANG,
                password,
                user_ids,
            })
            .await
            .map(|created| Some(created.game_match.id))
            .map_err(anyhow::Error::from)
            .map_err(|error| error.context("niangniang match creation"))
        },
        data::service::game_match::finish,
    );
}

#[cfg(not(feature = "official"))]
pub fn create_match(_room_service: &mut RoomService, _room_key: &str) {}

#[cfg(feature = "official")]
pub fn settle_round(
    service: &RoomService,
    key: &str,
    state: &share_type_public::games::niangniang::NiangniangStateEvent,
) {
    let Some(official_match) = service.room_official_match(key) else {
        return;
    };
    let Some(winner) = state.match_winner else {
        return;
    };
    let players = state.players.clone();
    official_match.spawn_settlement(move |official_match| async move {
        let Some(info) = official_match.wait().await else {
            return Ok(());
        };
        let game_match_id = info.id;
        let scores = players
            .iter()
            .filter_map(|p| {
                Some((
                    info.user_id(p.position as usize)?,
                    if p.position % 2 == winner { 1 } else { -1 },
                ))
            })
            .collect::<Vec<_>>();
        data::service::niangniang::settle(game_match_id, scores)
            .await
            .map_err(anyhow::Error::from)
            .map_err(|error| error.context(format!("niangniang match {game_match_id}")))
    });
}
#[cfg(not(feature = "official"))]
pub fn settle_round(
    _service: &RoomService,
    _key: &str,
    _state: &share_type_public::games::niangniang::NiangniangStateEvent,
) {
}

#[cfg(all(test, feature = "official"))]
#[path = "official/settlement_error_tests.rs"]
mod settlement_error_tests;
