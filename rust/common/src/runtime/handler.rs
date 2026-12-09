//! 游戏处理器接口及官方准入回调。

use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JoinAuthorization {
    pub can_create_room: bool,
    pub can_join_existing_room: bool,
    pub has_active_membership: bool,
    pub user_id: Option<i32>,
}

impl JoinAuthorization {
    pub const ALLOW_NONMEMBER: Self = Self {
        can_create_room: true,
        can_join_existing_room: true,
        has_active_membership: false,
        user_id: None,
    };
}

pub type JoinAuthorizationFuture =
    Pin<Box<dyn Future<Output = JoinAuthorization> + Send + 'static>>;

pub type StartAuthorizationFuture = Pin<Box<dyn Future<Output = bool> + Send + 'static>>;

pub trait GameHandler: Send + 'static {
    /// 注册到当前服务的全部游戏编号；同一处理器的多个玩法共享房间服务。
    fn game_ids(&self) -> Vec<share_type_public::GameId> {
        vec![self.game_id()]
    }

    fn accepts_game_id(&self, game_id: share_type_public::GameId) -> bool {
        self.game_ids().contains(&game_id)
    }

    fn after_common_request(
        &mut self,
        _room_service: &mut RoomService,
        _session_id: SessionId,
        _request: &ClientRequest,
        _dispatch: &mut Dispatch,
    ) {
        // Optional: override in games that need to enrich common responses/events.
    }

    fn normalize_common_request(&self, _request: &mut ClientRequest) {
        // Optional: override when a game needs to retire a formerly public common setting
        // without breaking older clients that still send it.
    }

    fn authorize_join(&self, _join: &share_type_public::WsJoinRequest) -> JoinAuthorizationFuture {
        Box::pin(async { JoinAuthorization::ALLOW_NONMEMBER })
    }

    fn requires_start_membership_refresh(&self) -> bool {
        false
    }

    fn refresh_start_membership(
        &self,
        _identity: OfficialStartIdentity,
    ) -> StartAuthorizationFuture {
        Box::pin(async { false })
    }

    fn supports_ai_players(&self) -> bool {
        false
    }

    /// 游戏可显式允许暂停期间读取牌桌状态等恢复请求。
    /// 游戏处理器仍负责检查会话及请求内容。
    fn allows_game_request_while_paused(&self, _route: i32) -> bool {
        false
    }

    /// 创建游戏状态。
    /// 在首个 JOIN 建房成功后立即调用，并将当前成员 populate 进去。
    fn build_game_state(&self) -> Box<dyn crate::game_state::GameState>;

    fn build_room_settings(&self) -> SettingsBuilderResult;

    fn game_id(&self) -> share_type_public::GameId;
    fn handle_game_request(
        &mut self,
        room_service: &mut RoomService,
        session_id: SessionId,
        request: ClientRequest,
    ) -> Dispatch;
    fn set_context(&mut self, _senders: SessionSenders, _room_service: Arc<Mutex<RoomService>>) {
        // Optional: override in games that need access to senders/room_service for event loops
    }
}
