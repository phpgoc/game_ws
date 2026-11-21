use crate::GameState;

use super::RoomService;

impl RoomService {
    /// 首次建房时先接管具体游戏状态，再填充成员。
    /// 调用方持有房间锁；任一初始化回调失败后须移除房间，使终止路径仍能访问部分状态。
    pub(crate) fn initialize_room_game_state(
        &mut self,
        room_key: &str,
        build: impl FnOnce() -> Box<dyn GameState>,
    ) {
        let members = self.room_members(room_key);
        let Some(entry) = self.rooms.get_mut(room_key) else {
            return;
        };
        entry.state = build();
        for (session_id, name, position, avatar) in members {
            entry.state.add_player(position, session_id, &name);
            entry.state.set_avatar(position, &avatar);
        }
    }
}
