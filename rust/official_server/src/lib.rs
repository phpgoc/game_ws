//! 官方游戏共用的注册清单。公开构建不启用私有 AI、会员和统计依赖。

use ws_common::GameRegistry;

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
    Ok(registry)
}
