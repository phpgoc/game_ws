//! 官方游戏共用的注册清单。公开构建不启用私有 AI、会员和统计依赖。

use ws_common::GameRegistry;

#[cfg(feature = "official")]
use std::{
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};
#[cfg(feature = "official")]
use ws_common::{UserRoomClaim, UserRoomClaimCache, UserRoomClaimFuture, UserRoomClaimOutcome};

#[cfg(feature = "official")]
use official_game_ai::{
    dominoes, landlord, niangniang, shenyang_mahjong, tractor, upgrade, who_is_landlord,
};

mod cli;
pub use cli::main;

pub fn game_registry() -> anyhow::Result<GameRegistry> {
    let mut registry = GameRegistry::new();
    registry.register(landlord::game::LandlordGameHandler::default())?;
    registry.register(shenyang_mahjong::game::ShenyangMahjongGameHandler::default())?;
    registry.register(tractor::game::TractorGameHandler::default())?;
    registry.register(upgrade::game::UpgradeGameHandler::default())?;
    registry.register(dominoes::game::DominoesGameHandler::default())?;
    registry.register(who_is_landlord::WhoIsLandlordHandler::default())?;
    registry.register(niangniang::NiangniangHandler::default())?;
    #[cfg(feature = "official")]
    let registry =
        registry.with_user_room_claim_cache(official_server_id(), Arc::new(DataUserRoomClaimCache));
    Ok(registry)
}

#[cfg(feature = "official")]
fn official_server_id() -> String {
    if let Ok(value) = std::env::var("OFFICIAL_SERVER_ID") {
        let value = value.trim();
        if !value.is_empty() {
            return value.to_owned();
        }
    }
    let started_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!("{}-{started_at}", std::process::id())
}

#[cfg(feature = "official")]
struct DataUserRoomClaimCache;

#[cfg(feature = "official")]
impl UserRoomClaimCache for DataUserRoomClaimCache {
    fn claim(&self, claim: UserRoomClaim) -> UserRoomClaimFuture<UserRoomClaimOutcome> {
        Box::pin(async move {
            let data_claim = official_game_ai::data::service::game_room::UserRoomClaim {
                game_id: i32::from(claim.game_id),
                room_key: claim.room_key,
                server_id: claim.server_id,
            };
            let result = official_game_ai::data::service::game_room::claim_user_room(
                claim.user_id,
                &data_claim,
            )
            .await?;
            Ok(match result {
                official_game_ai::data::service::game_room::UserRoomClaimResult::Claimed => {
                    UserRoomClaimOutcome::Claimed
                }
                official_game_ai::data::service::game_room::UserRoomClaimResult::AlreadyClaimed => {
                    UserRoomClaimOutcome::AlreadyClaimed
                }
                official_game_ai::data::service::game_room::UserRoomClaimResult::Conflict => {
                    UserRoomClaimOutcome::Conflict
                }
            })
        })
    }

    fn is_current_session(&self, user_id: i32, session_id: String) -> UserRoomClaimFuture<bool> {
        Box::pin(async move {
            official_game_ai::data::service::cache::is_current_session(user_id, &session_id)
                .await
                .map_err(Into::into)
        })
    }

    fn release(&self, claim: UserRoomClaim) -> UserRoomClaimFuture<bool> {
        Box::pin(async move {
            let data_claim = official_game_ai::data::service::game_room::UserRoomClaim {
                game_id: i32::from(claim.game_id),
                room_key: claim.room_key,
                server_id: claim.server_id,
            };
            official_game_ai::data::service::game_room::release_user_room(
                claim.user_id,
                &data_claim,
            )
            .await
            .map_err(Into::into)
        })
    }
}
