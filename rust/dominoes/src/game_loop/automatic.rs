use super::*;
use std::sync::OnceLock;
use ws_common::SessionId;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Turn {
    round: i32,
    revision: i32,
    position: usize,
    session: SessionId,
    source: DominoesActionSource,
}

impl Turn {
    fn current(state: &DominoesRoundState) -> Option<Self> {
        if state.phase != DominoesPhase::Play || state.remaining_seconds != 0 {
            return None;
        }
        let common = state.base.lock().expect("dominoes common state lock");
        if common.stop_requested || common.paused || common.players.len() != state.positions.len() {
            return None;
        }
        let position = state.current_position;
        Some(Self {
            round: state.round,
            revision: state.turn_revision,
            position,
            session: common.players.get(&position)?.0,
            source: automatic_source(&common, position)?,
        })
    }

    fn matches(self, state: &DominoesRoundState) -> bool {
        Self::current(state) == Some(self)
    }
}

#[derive(Debug)]
pub(super) struct Decision {
    turn: Turn,
    snapshot: Box<DominoesRoundState>,
    legal: Vec<WsDominoesLegalPlay>,
}

impl Decision {
    pub(super) fn new(state: &DominoesRoundState) -> Option<Self> {
        let turn = Turn::current(state)?;
        let legal = state.legal_plays(turn.position);
        if legal.len() < 2 {
            return None;
        }
        // 裁判推演用独立牌局，计算线程不能取得线上房间的同步锁。
        let mut snapshot = Box::new(state.clone());
        snapshot.base = Arc::default();
        Some(Self {
            turn,
            snapshot,
            legal,
        })
    }

    pub(super) fn calculate(
        self,
        choose: impl FnOnce(&DominoesRoundState, usize, &[WsDominoesLegalPlay]) -> WsDominoesLegalPlay,
    ) -> WsDominoesLegalPlay {
        choose(&self.snapshot, self.turn.position, &self.legal)
    }
}

pub(super) fn calculation_slots() -> Arc<Semaphore> {
    static SLOTS: OnceLock<Arc<Semaphore>> = OnceLock::new();
    Arc::clone(SLOTS.get_or_init(|| {
        let count = std::thread::available_parallelism()
            .map_or(1, usize::from)
            .clamp(1, 8);
        Arc::new(Semaphore::new(count))
    }))
}

impl GameLoop {
    async fn is_current_turn(&self, turn: Turn) -> bool {
        let room = self.service.lock().await;
        room_matches_common(&room, &self.key, &self.common)
            && turn.matches(&self.state.lock().expect("dominoes state lock"))
    }

    pub(super) async fn finish_decision(
        &self,
        decision: Decision,
        slots: Arc<Semaphore>,
        choose: impl FnOnce(&DominoesRoundState, usize, &[WsDominoesLegalPlay]) -> WsDominoesLegalPlay
        + Send
        + 'static,
    ) -> LoopStep {
        let turn = decision.turn;
        let work = async {
            let permit = slots.acquire_owned().await.ok()?;
            if !self.is_current_turn(turn).await {
                return None;
            }
            Some(
                tokio::task::spawn_blocking(move || {
                    // 异步等待结束后，许可依然跟随实际运行的计算线程。
                    let _permit = permit;
                    decision.calculate(choose)
                })
                .await,
            )
        };
        tokio::pin!(work);
        let selected = loop {
            tokio::select! {
                result = &mut work => match result {
                    Some(Ok(play)) => break Some(play),
                    Some(Err(error)) => {
                        ws_common::tracing::warn!(%error, "dominoes AI worker failed");
                        break None;
                    }
                    None => return LoopStep::Again,
                },
                _ = tokio::time::sleep(LOOP_POLL) => {
                    if !self.is_current_turn(turn).await {
                        return LoopStep::Again;
                    }
                }
            }
        };
        let room = self.service.lock().await;
        if !room_matches_common(&room, &self.key, &self.common) {
            return LoopStep::Stop;
        }
        let mut dispatch = Dispatch::default();
        let step = {
            let mut state = self.state.lock().expect("dominoes state lock");
            if !turn.matches(&state) {
                return LoopStep::Again;
            }
            commit_automatic_play(
                &mut state,
                &room,
                &self.key,
                turn.source,
                selected,
                &mut dispatch,
            )
        };
        if !dispatch.messages.is_empty() {
            send_dispatch(dispatch, &self.senders).await;
        }
        step
    }
}
