//! 非官方游戏入口；同一个扑克处理器注册德州及其变体。

use ws_common::GameRegistry;

pub fn game_registry() -> anyhow::Result<GameRegistry> {
    let mut registry = GameRegistry::new();
    registry.register(holdem::game::HoldemGameHandler::default())?;
    Ok(registry)
}
