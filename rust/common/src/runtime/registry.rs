//! 由 handler 声明 GameId 的服务内路由表。

use super::*;
use crate::callback::discard_callback_panic;

pub(super) struct GameSlot {
    pub(super) handler: Arc<Mutex<Box<dyn GameHandler>>>,
    pub(super) room_service: Arc<Mutex<RoomService>>,
}

/// 按 JOIN 中的 GameId 将连接分发到各自游戏运行时的注册表。
pub struct GameRegistry {
    official_scope: Option<Arc<dyn crate::OfficialTaskScope>>,
    pub(super) slots_by_game_id: HashMap<i32, Arc<GameSlot>>,
    pub(super) slots: Vec<Arc<GameSlot>>,
    pub(super) allow_unbound_single_game_requests: bool,
    pub(super) inbound_budget: Arc<Semaphore>,
    pub(super) inbound_transport: Arc<Semaphore>,
    pub(super) outbound_budget: Arc<Semaphore>,
    pub(super) authorization_slots: Arc<Semaphore>,
    pub(super) user_room_claim_cache: Option<Arc<dyn UserRoomClaimCache>>,
    pub(super) user_room_server_id: Option<String>,
    pub(super) user_room_claim_tasks: Arc<UserRoomClaimTasks>,
}

impl Default for GameRegistry {
    fn default() -> Self {
        Self {
            official_scope: None,
            slots_by_game_id: HashMap::new(),
            slots: Vec::new(),
            allow_unbound_single_game_requests: false,
            inbound_budget: inbound_queue::runtime_budget(),
            inbound_transport: inbound_queue::runtime_budget(),
            outbound_budget: message_queue::runtime_budget(),
            authorization_slots: Arc::new(Semaphore::new(MAX_CONCURRENT_AUTHORIZATIONS)),
            user_room_claim_cache: None,
            user_room_server_id: None,
            user_room_claim_tasks: Arc::new(UserRoomClaimTasks::default()),
        }
    }
}

impl GameRegistry {
    /// 创建空注册表。
    pub fn new() -> Self {
        Self::default()
    }

    /// 先固定实例，再注册所有游戏，避免不同房间继承不同的任务作用域。
    pub fn new_with_official_scope(scope: Arc<dyn crate::OfficialTaskScope>) -> Self {
        Self {
            official_scope: Some(scope),
            ..Self::default()
        }
    }

    pub(super) fn bind_authorization(
        &self,
        work: JoinAuthorizationFuture,
    ) -> JoinAuthorizationFuture {
        match &self.official_scope {
            Some(scope) => scope.authorize(work),
            None => work,
        }
    }

    /// 配置官方用户跨服务器房间占用缓存。
    pub fn with_user_room_claim_cache(
        mut self,
        server_id: impl Into<String>,
        cache: Arc<dyn UserRoomClaimCache>,
    ) -> Self {
        self.user_room_server_id = Some(server_id.into());
        self.user_room_claim_cache = Some(cache);
        self
    }

    /// 注册处理器声明的游戏编号；每个处理器拥有一个独立房间服务。
    pub fn register<H>(&mut self, handler: H) -> anyhow::Result<()>
    where
        H: GameHandler,
    {
        let accepted_ids = handler.game_ids();
        anyhow::ensure!(!accepted_ids.is_empty(), "game handler declares no GameId");
        anyhow::ensure!(
            accepted_ids.contains(&handler.game_id()),
            "game handler must declare its primary GameId"
        );
        let mut declared_ids = std::collections::HashSet::new();
        for game_id in &accepted_ids {
            anyhow::ensure!(
                declared_ids.insert(i32::from(*game_id)),
                "GameId {game_id:?} is declared more than once"
            );
            anyhow::ensure!(
                !self.slots_by_game_id.contains_key(&i32::from(*game_id)),
                "GameId {game_id:?} is already registered"
            );
        }

        let room_service = Arc::new(Mutex::new(RoomService::for_handler(
            handler.supports_ai_players(),
            self.official_scope.clone(),
        )));
        let handler: Arc<Mutex<Box<dyn GameHandler>>> = Arc::new(Mutex::new(Box::new(handler)));
        let slot = Arc::new(GameSlot {
            handler: Arc::clone(&handler),
            room_service: Arc::clone(&room_service),
        });
        for game_id in accepted_ids {
            self.slots_by_game_id
                .insert(i32::from(game_id), Arc::clone(&slot));
        }
        self.slots.push(Arc::clone(&slot));

        Ok(())
    }

    /// 返回 false 表示在初始化完成前收到停止，不再调用后续处理器。
    pub(super) async fn set_context(
        &self,
        senders: SessionSenders,
        stop: &mut StopSignal,
        startup_stop: &mut StopSignal,
    ) -> anyhow::Result<bool> {
        for (index, slot) in self.slots.iter().enumerate() {
            let mut handler = tokio::select! {
                biased;
                _ = stop.stopped() => return Ok(false),
                _ = startup_stop.stopped() => return Ok(false),
                handler = slot.handler.lock() => handler,
            };
            // 取得锁的同一次轮询也可能触发停止；不能再提交初始化副作用。
            if stop.is_stopped_or_disconnected() || startup_stop.is_stopped_or_disconnected() {
                return Ok(false);
            }
            let initialized = std::panic::catch_unwind(AssertUnwindSafe(|| {
                handler.set_context(Arc::clone(&senders), Arc::clone(&slot.room_service));
            }));
            // 初始化失败后不再调用此处理器；载荷析构可能重新访问处理器，
            // 必须先释放锁，再隔离析构异常，交回启动失败的统一清理路径。
            drop(handler);
            if let Err(panic) = initialized {
                discard_callback_panic(panic);
                anyhow::bail!("game context initialization panicked in slot {index}");
            }
            // 初始化回调可以同步请求停止；检查后再进入下一个处理器。
            if stop.is_stopped_or_disconnected() || startup_stop.is_stopped_or_disconnected() {
                return Ok(false);
            }
        }
        // 最后一个同步回调也可能发出停止，不能继续报告启动就绪。
        Ok(!stop.is_stopped_or_disconnected() && !startup_stop.is_stopped_or_disconnected())
    }

    pub(super) fn slot_for_game_id(
        &self,
        game_id: share_type_public::GameId,
    ) -> Option<Arc<GameSlot>> {
        self.slots_by_game_id.get(&i32::from(game_id)).cloned()
    }

    pub(super) fn first_slot(&self) -> Option<Arc<GameSlot>> {
        self.slots.first().cloned()
    }
}
