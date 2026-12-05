use super::*;

type State = Arc<std::sync::Mutex<LandlordLoopState>>;
type Registry = Arc<std::sync::Mutex<HashMap<String, State>>>;

#[derive(Clone)]
pub(super) struct LoopIdentity {
    key: String,
    state: State,
    pub(super) common: Arc<std::sync::Mutex<ws_common::CommonGameState>>,
    states: Registry,
}

impl LoopIdentity {
    pub(super) fn new(key: &str, state: &State, states: &Registry) -> Self {
        Self {
            key: key.to_owned(),
            state: state.clone(),
            common: state.lock().unwrap().base.clone(),
            states: states.clone(),
        }
    }

    pub(super) fn is_current(&self, room: &RoomService) -> bool {
        if !room_matches_common(room, &self.key, &self.common) {
            return false;
        }
        // 先确认房间，再检查当前锁，最后核对索引；损坏索引提前清理不能跳过监督。
        {
            let state = self.state.lock().unwrap();
            drop(state.base.lock().unwrap());
        }
        self.states
            .lock()
            .unwrap()
            .get(&self.key)
            .is_some_and(|state| Arc::ptr_eq(state, &self.state))
    }

    pub(super) async fn is_live(&self, service: &Arc<Mutex<RoomService>>) -> bool {
        let room = service.lock().await;
        self.is_current(&room)
    }

    pub(super) async fn sleep_or_stop(
        &self,
        service: &Arc<Mutex<RoomService>>,
        duration: Duration,
    ) -> bool {
        let deadline = tokio::time::Instant::now() + duration;
        loop {
            {
                let room = service.lock().await;
                if !self.is_current(&room) || loop_should_stop(&self.state) {
                    return true;
                }
            }
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep_until(
                deadline.min(tokio::time::Instant::now() + Duration::from_millis(100)),
            )
            .await;
        }
    }

    pub(super) async fn cleanup(&self, service: &Arc<Mutex<RoomService>>) {
        let mut room = service.lock().await;
        if self.is_current(&room) {
            room.clear_room_game_state_if_same(&self.key, &self.common);
        }
        let mut states = self.states.lock().unwrap();
        if states
            .get(&self.key)
            .is_some_and(|state| Arc::ptr_eq(state, &self.state))
        {
            states.remove(&self.key);
        }
    }
}
