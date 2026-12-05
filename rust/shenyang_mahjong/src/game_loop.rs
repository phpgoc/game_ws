//! 沈阳麻将的后台牌局循环。
//!
//! 动作请求在 `game` 模块中同步修改状态；本模块负责定时唤醒、处理响应
//! 超时、标记离线玩家并驱动托管行动。循环不会自行推断牌型，只调用动作层
//! 的公开入口，保持手动和自动路径一致。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use share_type_public::{WsCode, WsPositionEvent};
use tokio::sync::Mutex;
use ws_common::{RoomService, SessionSenders};

#[cfg(feature = "official")]
mod automatic;
use crate::game::{
    LoopStateRegistry, current_play_time, perform_discard, push_phase_change,
    push_private_deal_events, push_room_event, redeal_after_settlement_with_configs,
    resolve_claim_window, settle_draw, settlement_time,
};
use crate::game_state::{ClaimResponse, ShenyangMahjongLoopState};
use share_type_public::games::shenyang_mahjong::{
    ShenyangMahjongPhase, WsShenyangMahjongActionContext,
};

fn auto_discard_tile(state: &ShenyangMahjongLoopState, position: usize) -> Option<i32> {
    // 托管优先弃出最后摸到的牌；若该牌已被动作消耗，则退回到手牌最后一张，
    // 保证异常状态也能结束回合而不死循环。
    if let Some(tile) = state.last_drawn_tile
        && state
            .hands
            .get(&position)
            .map(|hand| hand.contains(&tile))
            .unwrap_or(false)
    {
        return Some(tile);
    }
    state
        .hands
        .get(&position)
        .and_then(|hand| hand.last().copied())
}

async fn deliver(dispatch: ws_common::Dispatch, senders: &SessionSenders) {
    let mut frames = Vec::with_capacity(dispatch.messages.len());
    for message in dispatch.messages {
        if let Ok(frame) = ws_common::to_text_message(&message.payload) {
            frames.push((message.recipient, frame));
        }
    }
    let senders = senders.lock().await;
    for (session_id, frame) in frames {
        if let Some(tx) = senders.get(&session_id) {
            let _ = tx.send(frame);
        }
    }
}

fn should_stop(state: &ShenyangMahjongLoopState) -> bool {
    let common = state.base.lock().unwrap();
    common.stop_requested()
        || (state.phase == ShenyangMahjongPhase::Settlement && common.players.len() != 4)
}

fn perform_auto_discard_or_settle(
    room_service: &RoomService,
    room_key: &str,
    state: &mut ShenyangMahjongLoopState,
    configs: &HashMap<String, i32>,
    dispatch: &mut ws_common::Dispatch,
    position: usize,
    tile: Option<i32>,
) -> bool {
    // 托管弃牌失败时直接流局，避免后台循环反复尝试一个已经不合法的状态。
    let discarded = tile.is_some_and(|tile| {
        perform_discard(
            room_service,
            room_key,
            state,
            configs,
            dispatch,
            position,
            tile,
        )
    });
    if !discarded {
        settle_draw(room_service, room_key, state, configs, dispatch);
    }
    discarded
}

fn room_uses_common_state(
    room: &RoomService,
    room_key: &str,
    common: &Arc<std::sync::Mutex<ws_common::CommonGameState>>,
) -> bool {
    room.room_common_state(room_key)
        .is_some_and(|current| Arc::ptr_eq(&current, common))
}

fn loop_is_registered(
    loops: &LoopStateRegistry,
    key: &str,
    state: &Arc<std::sync::Mutex<ShenyangMahjongLoopState>>,
) -> bool {
    loops
        .lock()
        .unwrap()
        .get(key)
        .is_some_and(|current| Arc::ptr_eq(current, state))
}

#[cfg(test)]
fn should_resolve_timed_out_claims(state: &ShenyangMahjongLoopState) -> bool {
    state.turn_countdown() == 0 && state.claim_window.is_some()
}

fn timed_out_positions(state: &ShenyangMahjongLoopState) -> Vec<usize> {
    if state.turn_countdown() != 0 {
        return Vec::new();
    }
    if let Some(claim_window) = &state.claim_window {
        return claim_window
            .eligible_positions
            .iter()
            .copied()
            .filter(|position| !claim_window.responses.contains_key(position))
            .collect();
    }
    vec![state.current_position]
}

fn apply_timeout_control(
    state: &mut ShenyangMahjongLoopState,
    authorizations: &[(usize, bool)],
) -> Vec<(usize, bool)> {
    // 抢牌窗口超时只表示玩家放弃本次吃、碰、杠、胡机会，不能据此判定玩家暂离。
    // 否则一次未响应的抢牌会开启 AI 托管，导致玩家之后连自己的摸牌回合都看不到。
    if state.turn_countdown() != 0 || state.claim_window.is_some() {
        return Vec::new();
    }
    let still_waiting = timed_out_positions(state);
    let mut newly_away = Vec::new();
    for &(position, authorized) in authorizations {
        if !still_waiting.contains(&position) || state.is_ai_controlled_position(position) {
            continue;
        }
        let mut base = state.base.lock().unwrap();
        let marked_away = base.mark_away(position);
        if authorized {
            base.mark_ai_takeover_position(position);
        }
        if marked_away {
            newly_away.push((position, authorized));
        }
    }
    newly_away
}

fn mark_timeout_control(
    room: &RoomService,
    room_key: &str,
    state: &mut ShenyangMahjongLoopState,
    dispatch: &mut ws_common::Dispatch,
) {
    if state.turn_countdown() != 0 || state.claim_window.is_some() {
        return;
    }
    let position = state.current_position;
    let authorized = state.base.lock().unwrap().is_member_position(position);
    for (position, is_ai_takeover) in apply_timeout_control(state, &[(position, authorized)]) {
        push_room_event(
            room,
            room_key,
            state,
            dispatch,
            WsCode::AWAY as i32,
            WsPositionEvent {
                position: position as i32,
                is_ai_takeover,
            },
        );
    }
}

fn finish_claims(
    room: &RoomService,
    room_key: &str,
    state: &mut ShenyangMahjongLoopState,
    configs: &HashMap<String, i32>,
    dispatch: &mut ws_common::Dispatch,
) {
    let expired = state.turn_countdown() == 0;
    if let Some(window) = state.claim_window.as_mut() {
        if expired {
            for position in &window.eligible_positions {
                window
                    .responses
                    .entry(*position)
                    .or_insert(ClaimResponse::Pass);
            }
        }
        if window
            .eligible_positions
            .iter()
            .all(|p| window.responses.contains_key(p))
        {
            resolve_claim_window(room, room_key, state, configs, dispatch);
        }
    }
}

pub(crate) fn resolve_timeout(
    room: &RoomService,
    room_key: &str,
    state: &mut ShenyangMahjongLoopState,
    configs: &HashMap<String, i32>,
    dispatch: &mut ws_common::Dispatch,
) -> bool {
    if state.phase != ShenyangMahjongPhase::Play
        || state.stop_requested()
        || state.is_paused()
        || state.turn_countdown() != 0
    {
        return false;
    }
    mark_timeout_control(room, room_key, state, dispatch);
    if state.claim_window.is_some() {
        finish_claims(room, room_key, state, configs, dispatch);
    } else {
        let position = state.current_position;
        let tile = auto_discard_tile(state, position);
        perform_auto_discard_or_settle(room, room_key, state, configs, dispatch, position, tile);
    }
    true
}

fn advance_play(
    room: &RoomService,
    room_key: &str,
    state: &mut ShenyangMahjongLoopState,
    configs: &HashMap<String, i32>,
    dispatch: &mut ws_common::Dispatch,
) {
    if resolve_timeout(room, room_key, state, configs, dispatch) {
        return;
    }
    let countdown = state.turn_countdown();
    if countdown > 0 {
        state.set_turn_countdown(countdown - 1);
    }
}

struct LoopWindow {
    phase: ShenyangMahjongPhase,
    action: WsShenyangMahjongActionContext,
    pause_revision: u64,
}

impl LoopWindow {
    fn current(state: &ShenyangMahjongLoopState) -> Self {
        Self {
            phase: state.phase,
            action: state.action_context(),
            pause_revision: state.pause_revision,
        }
    }

    fn matches(&self, state: &ShenyangMahjongLoopState) -> bool {
        state.phase == self.phase
            && !state.is_paused()
            && state.pause_revision == self.pause_revision
            && state.is_current_action_context(&self.action)
    }
}

fn advance_window(
    room: &RoomService,
    room_key: &str,
    game: &mut ShenyangMahjongLoopState,
    configs: &HashMap<String, i32>,
    dispatch: &mut ws_common::Dispatch,
    scheduled: &LoopWindow,
) {
    // 弃牌、杠后补牌、抢牌结算等都可能在睡眠或等待服务锁时开启下一手。
    if !scheduled.matches(game) {
        return;
    }
    match scheduled.phase {
        ShenyangMahjongPhase::Start => {
            game.deal_new_round();
            game.set_turn_countdown(current_play_time(configs));
            push_phase_change(
                room,
                room_key,
                game,
                dispatch,
                game.phase,
                game.current_position,
                game.turn_countdown(),
            );
            push_private_deal_events(room, room_key, game, configs, dispatch);
            push_room_event(
                room,
                room_key,
                game,
                dispatch,
                WsCode::CHANGE_DEAL as i32,
                serde_json::json!({
                    "position": game.current_position as i32,
                    "turn_countdown": game.turn_countdown() as i32,
                }),
            );
        }
        ShenyangMahjongPhase::Play => {
            advance_play(room, room_key, game, configs, dispatch);
        }
        ShenyangMahjongPhase::Settlement => {
            redeal_after_settlement_with_configs(game, configs);
            push_phase_change(
                room,
                room_key,
                game,
                dispatch,
                game.phase,
                game.current_position,
                game.turn_countdown(),
            );
        }
    }
}

struct LoopIdentity<'a> {
    key: &'a str,
    state: &'a Arc<std::sync::Mutex<ShenyangMahjongLoopState>>,
    common: &'a Arc<std::sync::Mutex<ws_common::CommonGameState>>,
    loops: &'a LoopStateRegistry,
}

impl LoopIdentity<'_> {
    fn should_stop(&self, room: &RoomService) -> bool {
        // 房间已换局时不能再读旧锁；当前实例仍先检查损坏，再检查索引。
        !room_uses_common_state(room, self.key, self.common)
            || should_stop(&self.state.lock().unwrap())
            || !loop_is_registered(self.loops, self.key, self.state)
    }

    async fn sleep_or_stop(&self, service: &Arc<Mutex<RoomService>>, duration: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + duration;
        loop {
            {
                let room = service.lock().await;
                if self.should_stop(&room) {
                    return true;
                }
            }
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            // 服务锁竞争耗时计入原窗口，不能在解锁后再补满旧等待。
            tokio::time::sleep_until(
                deadline.min(tokio::time::Instant::now() + Duration::from_millis(100)),
            )
            .await;
        }
    }
}

pub(crate) fn start_game_loop(
    room_key: String,
    state: Arc<std::sync::Mutex<ShenyangMahjongLoopState>>,
    room_service: Arc<Mutex<RoomService>>,
    senders: SessionSenders,
    loop_states: LoopStateRegistry,
    guard: ws_common::GameLoopGuard,
) {
    // 每个房间只启动一个循环；结束后清理 registry 中的旧句柄，重建同名房间
    // 时不会被上一局残留任务阻塞。
    let supervisor_service = Arc::clone(&room_service);
    let supervisor_senders = Arc::clone(&senders);
    guard.spawn(supervisor_service, supervisor_senders, async move {
        let common = { Arc::clone(&state.lock().unwrap().base) };
        let configs: HashMap<String, i32> = room_service
            .lock()
            .await
            .room_configs(&room_key)
            .unwrap_or_default();

        let identity = LoopIdentity {
            key: &room_key,
            state: &state,
            common: &common,
            loops: &loop_states,
        };
        loop {
            let (scheduled, paused) = {
                let room = room_service.lock().await;
                if identity.should_stop(&room) {
                    break;
                }
                let game = state.lock().unwrap();
                (LoopWindow::current(&game), game.is_paused())
            };
            if paused {
                if identity
                    .sleep_or_stop(&room_service, Duration::from_secs(1))
                    .await
                {
                    break;
                }
                continue;
            }
            let wait = match scheduled.phase {
                ShenyangMahjongPhase::Start => Duration::ZERO,
                ShenyangMahjongPhase::Play => Duration::from_secs(1),
                ShenyangMahjongPhase::Settlement => Duration::from_secs(settlement_time(&configs)),
            };
            if !wait.is_zero() && identity.sleep_or_stop(&room_service, wait).await {
                break;
            }

            let room = room_service.lock().await;
            if !room_uses_common_state(&room, &room_key, &common) {
                break;
            }
            let mut dispatch = ws_common::Dispatch::default();
            #[cfg(feature = "official")]
            let mut pending = None;
            {
                let mut game = state.lock().unwrap();
                // 先检查当前实例是否损坏，避免索引被提前清理后静默退出。
                if should_stop(&game) || !loop_is_registered(&loop_states, &room_key, &state) {
                    break;
                }
                #[cfg(feature = "official")]
                if scheduled.matches(&game) && scheduled.phase == ShenyangMahjongPhase::Play {
                    mark_timeout_control(&room, &room_key, &mut game, &mut dispatch);
                    pending = automatic::Pending::new(&game, &configs);
                }
                #[cfg(feature = "official")]
                let run_tick = pending.is_none();
                #[cfg(not(feature = "official"))]
                let run_tick = true;
                if run_tick {
                    advance_window(
                        &room,
                        &room_key,
                        &mut game,
                        &configs,
                        &mut dispatch,
                        &scheduled,
                    );
                }
            }
            // 与前台请求一致，保留房间服务锁直至消息入队。牌局锁已释放，
            // 发送只写有界队列，慢连接不会阻塞其他成员。
            if !dispatch.messages.is_empty() {
                deliver(dispatch, &senders).await;
            }
            drop(room);
            #[cfg(feature = "official")]
            if let Some(pending) = pending {
                let live = automatic::Live {
                    room_service: &room_service,
                    room_key: &room_key,
                    state: &state,
                    common: &common,
                    loops: &loop_states,
                    configs: &configs,
                    senders: &senders,
                };
                live.finish(
                    pending,
                    automatic::calculation_slots(),
                    crate::ai::AutomaticJob::decide,
                )
                .await;
            }
        }

        // 与请求处理使用同一锁顺序，避免旧循环清除共享同一 CommonGameState 的新牌局。
        let mut room = room_service.lock().await;
        let should_cleanup = {
            let mut states = loop_states.lock().unwrap();
            if states
                .get(&room_key)
                .is_some_and(|current| Arc::ptr_eq(current, &state))
            {
                states.remove(&room_key);
                true
            } else {
                false
            }
        };
        if should_cleanup {
            room.clear_room_game_state_if_same(&room_key, &common);
        }
    });
}

#[cfg(test)]
#[path = "game_loop/coverage_tests.rs"]
mod coverage_tests;

#[cfg(test)]
#[path = "game_loop/ordering_tests.rs"]
mod ordering_tests;

#[cfg(test)]
#[path = "game_loop/timer_tests.rs"]
mod timer_tests;

#[cfg(test)]
#[path = "game_loop/pruned_failure_tests.rs"]
mod pruned_failure_tests;

#[cfg(test)]
#[path = "game_loop/wait_tests.rs"]
mod wait_tests;

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use ws_common::CommonGameState;

    use super::*;

    #[test]
    fn auto_discard_falls_back_to_the_last_tile_in_hand() {
        let base = Arc::new(Mutex::new(CommonGameState::default()));
        let mut state = ShenyangMahjongLoopState::new(base);
        state.hands.insert(0, vec![1, 2, 9]);
        state.last_drawn_tile = Some(8);

        assert_eq!(auto_discard_tile(&state, 0), Some(9));
    }

    #[test]
    fn auto_discard_prefers_the_last_drawn_tile() {
        let base = Arc::new(Mutex::new(CommonGameState::default()));
        let mut state = ShenyangMahjongLoopState::new(base);
        state.hands.insert(0, vec![1, 2, 9]);
        state.last_drawn_tile = Some(2);

        assert_eq!(auto_discard_tile(&state, 0), Some(2));
    }

    #[test]
    fn failed_auto_discard_settles_round() {
        let base = Arc::new(Mutex::new(CommonGameState::default()));
        let mut state = ShenyangMahjongLoopState::new(base);
        state.phase = ShenyangMahjongPhase::Play;
        state.current_position = 0;
        state
            .hands
            .insert(0, vec![4, 5, 6, 11, 12, 13, 21, 22, 23, 31, 31, 32, 33, 99]);
        state.discards.insert(0, Vec::new());
        state.wall = vec![36];
        state.last_drawn_tile = Some(4);
        let original_hand = state.hands.get(&0).cloned().unwrap();
        let mut dispatch = ws_common::Dispatch::default();

        assert!(!perform_auto_discard_or_settle(
            &RoomService::default(),
            "room",
            &mut state,
            &HashMap::new(),
            &mut dispatch,
            0,
            Some(4),
        ));

        assert_eq!(state.phase, ShenyangMahjongPhase::Settlement);
        assert!(
            state
                .settlement
                .as_ref()
                .is_some_and(|settlement| settlement.winner_positions.is_empty())
        );
        assert_eq!(state.hands.get(&0), Some(&original_hand));
        assert!(state.discards.get(&0).unwrap().is_empty());
    }

    #[test]
    fn missing_auto_discard_tile_settles_round() {
        let base = Arc::new(Mutex::new(CommonGameState::default()));
        let mut state = ShenyangMahjongLoopState::new(base);
        state.phase = ShenyangMahjongPhase::Play;
        state.current_position = 0;
        state.hands.insert(0, Vec::new());
        state.discards.insert(0, Vec::new());
        let mut dispatch = ws_common::Dispatch::default();

        assert!(!perform_auto_discard_or_settle(
            &RoomService::default(),
            "room",
            &mut state,
            &HashMap::new(),
            &mut dispatch,
            0,
            None,
        ));

        assert_eq!(state.phase, ShenyangMahjongPhase::Settlement);
        assert!(
            state
                .settlement
                .as_ref()
                .is_some_and(|settlement| settlement.winner_positions.is_empty())
        );
    }

    #[test]
    fn successful_auto_discard_keeps_round_playing() {
        let base = Arc::new(Mutex::new(CommonGameState::default()));
        let mut state = ShenyangMahjongLoopState::new(base);
        state.phase = ShenyangMahjongPhase::Play;
        state.current_position = 0;
        state
            .hands
            .insert(0, vec![4, 5, 6, 11, 12, 13, 21, 22, 23, 31, 31, 32, 33, 34]);
        state.discards.insert(0, Vec::new());
        state.wall = vec![36];
        state.last_drawn_tile = Some(4);
        let mut dispatch = ws_common::Dispatch::default();

        assert!(perform_auto_discard_or_settle(
            &RoomService::default(),
            "room",
            &mut state,
            &HashMap::new(),
            &mut dispatch,
            0,
            Some(4),
        ));

        assert_eq!(state.phase, ShenyangMahjongPhase::Play);
        assert!(state.settlement.is_none());
        assert_eq!(state.discards.get(&0), Some(&vec![4]));
        assert!(state.hands.get(&0).unwrap().contains(&36));
    }

    #[test]
    fn timed_out_empty_claim_window_is_resolved() {
        let base = Arc::new(Mutex::new(CommonGameState::default()));
        let mut state = ShenyangMahjongLoopState::new(base);
        state.claim_window = Some(crate::game_state::ClaimWindowState {
            tile: 3,
            from_position: 0,
            kind: crate::game_state::ClaimWindowKind::Discard,
            eligible_positions: Vec::new(),
            responses: HashMap::new(),
        });
        state.set_turn_countdown(0);

        assert!(should_resolve_timed_out_claims(&state));
    }

    #[test]
    fn member_timeout_marks_away_and_enables_ai_takeover() {
        let base = Arc::new(Mutex::new(CommonGameState::default()));
        base.lock().unwrap().add_player(0, 1, "member");
        let mut state = ShenyangMahjongLoopState::new(base);
        state.phase = ShenyangMahjongPhase::Play;
        state.current_position = 0;
        state.set_turn_countdown(0);

        let newly_away = apply_timeout_control(&mut state, &[(0, true)]);

        assert_eq!(newly_away, vec![(0, true)]);
        assert!(state.is_away(0));
        assert!(state.is_ai_controlled_position(0));
    }

    #[test]
    fn nonmember_timeout_marks_away_without_ai_takeover() {
        let base = Arc::new(Mutex::new(CommonGameState::default()));
        base.lock().unwrap().add_player(0, 1, "nonmember");
        let mut state = ShenyangMahjongLoopState::new(base);
        state.phase = ShenyangMahjongPhase::Play;
        state.current_position = 0;
        state.set_turn_countdown(0);

        let newly_away = apply_timeout_control(&mut state, &[(0, false)]);

        assert_eq!(newly_away, vec![(0, false)]);
        assert!(state.is_away(0));
        assert!(!state.is_ai_controlled_position(0));
    }
}
