//! 官方游戏共用的注册清单。公开构建不启用私有 AI、会员和统计依赖。

use ws_common::GameRegistry;

#[cfg(feature = "official")]
use std::{
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};
#[cfg(feature = "official")]
use ws_common::{
    JoinAuthorization, JoinAuthorizationFuture, OfficialTaskFuture, OfficialTaskScope,
    UserRoomClaim, UserRoomClaimCache, UserRoomClaimFuture, UserRoomClaimOutcome,
};

#[cfg(feature = "official")]
use official_game_ai::{
    data::DataContext, dominoes, landlord, niangniang, shenyang_mahjong, tractor, upgrade,
    who_is_landlord,
};

mod cli;
pub use cli::main;

pub fn game_registry(
    #[cfg(feature = "official")] context: DataContext,
) -> anyhow::Result<GameRegistry> {
    #[cfg(feature = "official")]
    let mut registry = {
        let services = Arc::new(OfficialData(context));
        GameRegistry::new_with_official_scope(services.clone())
            .with_user_room_claim_cache(official_server_id(), services)
    };
    #[cfg(not(feature = "official"))]
    let mut registry = GameRegistry::new();
    registry.register(landlord::game::LandlordGameHandler::default())?;
    registry.register(shenyang_mahjong::game::ShenyangMahjongGameHandler::default())?;
    registry.register(tractor::game::TractorGameHandler::default())?;
    registry.register(upgrade::game::UpgradeGameHandler::default())?;
    registry.register(dominoes::game::DominoesGameHandler::default())?;
    registry.register(who_is_landlord::WhoIsLandlordHandler::default())?;
    registry.register(niangniang::NiangniangHandler::default())?;
    Ok(registry)
}

#[cfg(feature = "official")]
fn official_server_id() -> String {
    let instance = std::env::var("OFFICIAL_SERVER_ID").unwrap_or_default();
    let started_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!("{instance}-{}-{started_at}", std::process::id())
}

#[cfg(feature = "official")]
struct OfficialData(DataContext);

#[cfg(feature = "official")]
impl std::fmt::Debug for OfficialData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("OfficialData")
    }
}

#[cfg(feature = "official")]
impl OfficialData {
    fn bind<T: Send + 'static>(&self, work: UserRoomClaimFuture<T>) -> UserRoomClaimFuture<T> {
        let context = self.0.clone();
        Box::pin(async move { context.scope(work).await? })
    }
}

#[cfg(feature = "official")]
impl OfficialTaskScope for OfficialData {
    fn authorize(&self, work: JoinAuthorizationFuture) -> JoinAuthorizationFuture {
        let context = self.0.clone();
        Box::pin(async move {
            context.scope(work).await.unwrap_or(JoinAuthorization {
                can_create_room: false,
                can_join_existing_room: false,
                has_active_membership: false,
                user_id: None,
            })
        })
    }

    fn background(&self, work: OfficialTaskFuture) -> OfficialTaskFuture {
        self.bind(work)
    }
}

#[cfg(feature = "official")]
impl UserRoomClaimCache for OfficialData {
    fn claim(
        &self,
        claim: UserRoomClaim,
        session: String,
        previous: Option<String>,
    ) -> UserRoomClaimFuture<UserRoomClaimOutcome> {
        self.bind(Box::pin(async move {
            use official_game_ai::data::service::game_room::{
                UserRoomClaimResult, claim_user_room,
            };
            let location = ws_common::WsOccupiedRoom {
                game: format!("{:?}", claim.game_id).to_ascii_lowercase(),
                room: claim.room_key,
            };
            Ok(
                match claim_user_room(
                    claim.user_id,
                    &session,
                    &location,
                    &claim.owner,
                    previous.as_deref(),
                )
                .await?
                {
                    UserRoomClaimResult::Claimed => UserRoomClaimOutcome::Claimed,
                    UserRoomClaimResult::Conflict(room) => UserRoomClaimOutcome::Conflict(room),
                    UserRoomClaimResult::Inactive => UserRoomClaimOutcome::Inactive,
                },
            )
        }))
    }

    fn is_current_session(&self, user_id: i32, session_id: String) -> UserRoomClaimFuture<bool> {
        self.bind(Box::pin(async move {
            official_game_ai::data::service::cache::is_current_session(user_id, &session_id)
                .await
                .map_err(Into::into)
        }))
    }

    fn verify_server_lease(&self) -> UserRoomClaimFuture<bool> {
        self.bind(Box::pin(async {
            official_game_ai::data::service::game_room::verify_user_room_server_lease()
                .await
                .map_err(Into::into)
        }))
    }

    fn release(&self, claim: UserRoomClaim) -> UserRoomClaimFuture<bool> {
        self.bind(Box::pin(async move {
            official_game_ai::data::service::game_room::release_user_room(
                claim.user_id,
                &claim.owner,
            )
            .await
            .map_err(Into::into)
        }))
    }
}
