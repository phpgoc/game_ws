use super::{tests::running, *};
use futures_util::poll;
use share_type_public::{GameId, Routes};
use std::{future::Future, pin::Pin};
use ws_common::{ClientRequest, session_sender_channel};

fn table(phase: TractorPhase) -> Loop {
    let table = running(phase);
    {
        let mut state = table.state.lock().unwrap();
        state.hands = HashMap::from([
            (0, vec![13, 3, 10, 11]),
            (1, vec![4, 5]),
            (2, vec![6, 7]),
            (3, vec![8, 9]),
        ]);
        state.rules.bottom_card_count = 2;
        state.rules.trump_suit = Some(share_type_public::TractorSuit::HEART);
        state.set_turn_countdown(10);
    }
    table
}

// sleep_or_stop 按 100ms 分段，必须轮询每一段；只等待一次墙钟时间不会
// 驱动尚未 spawn 的真实 run Future，不能用它证明已走到服务锁等待点。
async fn finish_sleep(mut running: Pin<&mut impl Future<Output = ()>>) {
    for _ in 0..10 {
        tokio::time::sleep(Duration::from_millis(110)).await;
        assert!(poll!(running.as_mut()).is_pending());
    }
}

fn common_request(room: &mut RoomService, session: u64, route: Routes) {
    let dispatch = room
        .handle_common_request(
            session,
            &ClientRequest {
                route: route as i32,
                data: serde_json::Value::Null,
            },
            GameId::TRACTOR,
            crate::game_setting::build_tractor_settings,
        )
        .unwrap();
    assert!(!dispatch.messages.is_empty());
}

async fn check_old_wake(
    phase: TractorPhase,
    mutate: impl FnOnce(&mut RoomService, &TractorStateHandle),
) {
    let table = table(phase);
    let state = table.state.clone();
    let common = table.common.clone();
    let service = table.service.clone();
    let (sender, mut receiver, _) = session_sender_channel(32);
    table.senders.lock().await.insert(1, sender);
    let running = table.run();
    tokio::pin!(running);
    assert!(poll!(&mut running).is_pending());
    assert_eq!(
        common.lock().unwrap().turn_countdown,
        10,
        "a new manual window must wait one second before its first decrement"
    );
    let mut room = service.lock().await;
    finish_sleep(running.as_mut()).await;
    assert_eq!(common.lock().unwrap().turn_countdown, 10);
    mutate(&mut room, &state);
    let before = serde_json::to_value(state.lock().unwrap().snapshot()).unwrap();
    let hands_before = state.lock().unwrap().hands.clone();
    let seconds = common.lock().unwrap().turn_countdown;
    drop(room);
    assert!(poll!(&mut running).is_pending());
    let after = serde_json::to_value(state.lock().unwrap().snapshot()).unwrap();
    let hands_after = state.lock().unwrap().hands.clone();
    let countdown = common.lock().unwrap().turn_countdown;
    let stale_broadcast = receiver.try_recv().is_ok();
    // 新安排的完整一秒必须仍能正常扣减；不能靠永久跳过来通过回归。
    finish_sleep(running.as_mut()).await;
    let next_countdown = common.lock().unwrap().turn_countdown;
    common.lock().unwrap().request_stop();
    tokio::time::timeout(Duration::from_secs(2), &mut running)
        .await
        .unwrap();
    assert_eq!(
        after, before,
        "an old wake must not mutate the replacement window"
    );
    assert_eq!(hands_after, hands_before);
    assert!(
        !stale_broadcast,
        "an obsolete wake must not emit game events"
    );
    assert_eq!(countdown, seconds);
    assert_eq!(
        next_countdown,
        seconds - 1,
        "a new full tick still advances the countdown"
    );
}

#[tokio::test]
async fn brief_pause_while_the_old_tick_waits_for_the_room_keeps_the_countdown() {
    check_old_wake(TractorPhase::Play, |room, _| {
        common_request(room, 1, Routes::PAUSE);
        common_request(room, 1, Routes::RESUME);
    })
    .await;
}

#[tokio::test]
async fn brief_pause_preserves_the_full_bottom_window() {
    check_old_wake(TractorPhase::Bury, |room, _| {
        common_request(room, 1, Routes::PAUSE);
        common_request(room, 1, Routes::RESUME);
    })
    .await;
}

#[tokio::test]
async fn manual_play_does_not_lend_its_old_tick_to_the_next_player() {
    check_old_wake(TractorPhase::Play, |_, state| {
        let mut state = state.lock().unwrap();
        state.play_cards(0, "u1".to_owned(), vec![13]).unwrap();
        state.set_turn_countdown(30);
        assert_eq!(state.current_position, 1);
    })
    .await;
}

#[tokio::test]
async fn completed_trick_back_to_the_same_player_still_gets_its_full_window() {
    check_old_wake(TractorPhase::Play, |_, state| {
        let mut state = state.lock().unwrap();
        for (position, card) in [(0, 13), (1, 4), (2, 6), (3, 8)] {
            state
                .play_cards(position, format!("u{}", position + 1), vec![card])
                .unwrap();
        }
        state.set_turn_countdown(30);
        assert_eq!(state.current_position, 0);
        assert_eq!(state.trick_index, 1);
    })
    .await;
}

#[tokio::test]
async fn manual_bury_does_not_lend_its_old_tick_to_the_first_play() {
    check_old_wake(TractorPhase::Bury, |_, state| {
        let mut state = state.lock().unwrap();
        state.bury_bottom(0, vec![10, 11]).unwrap();
        state.set_turn_countdown(30);
        assert_eq!(state.phase, TractorPhase::Play);
        assert_eq!(state.current_position, 0);
    })
    .await;
}

#[tokio::test]
async fn unrelated_presence_and_repeated_resume_keep_the_current_tick() {
    let table = table(TractorPhase::Play);
    let turn = automatic::Turn::capture(&table.state);
    {
        let mut room = table.service.lock().await;
        common_request(&mut room, 2, Routes::AWAY);
        common_request(&mut room, 2, Routes::BACK);
        common_request(&mut room, 1, Routes::RESUME);
    }
    table.step(turn).await;
    assert_eq!(table.common.lock().unwrap().turn_countdown, 9);
    assert!(table.state.lock().unwrap().current_trick.is_empty());
}

#[tokio::test]
async fn returning_from_a_short_takeover_wait_cannot_accelerate_the_human_countdown() {
    let mut table = table(TractorPhase::Play);
    table.configs.insert(KEY_AI_ACTION_TIME.to_owned(), 1);
    {
        let mut common = table.common.lock().unwrap();
        common.set_member_position(0, true);
        common.mark_away(0);
        common.mark_ai_takeover_position(0);
    }
    let common = table.common.clone();
    let state = table.state.clone();
    let service = table.service.clone();
    let running = table.run();
    tokio::pin!(running);
    assert!(poll!(&mut running).is_pending());
    let mut room = service.lock().await;
    tokio::time::sleep(Duration::from_millis(110)).await;
    assert!(poll!(&mut running).is_pending());
    common_request(&mut room, 1, Routes::BACK);
    assert!(!common.lock().unwrap().is_ai_takeover_position(0));
    let before = serde_json::to_value(state.lock().unwrap().snapshot()).unwrap();
    let seconds = common.lock().unwrap().turn_countdown;
    drop(room);
    assert!(poll!(&mut running).is_pending());
    let after = serde_json::to_value(state.lock().unwrap().snapshot()).unwrap();
    let countdown = common.lock().unwrap().turn_countdown;
    for _ in 0..3 {
        tokio::time::sleep(Duration::from_millis(110)).await;
        assert!(poll!(&mut running).is_pending());
    }
    let early = common.lock().unwrap().turn_countdown;
    for _ in 0..7 {
        tokio::time::sleep(Duration::from_millis(110)).await;
        assert!(poll!(&mut running).is_pending());
    }
    let full_tick = common.lock().unwrap().turn_countdown;
    common.lock().unwrap().request_stop();
    tokio::time::timeout(Duration::from_secs(2), &mut running)
        .await
        .unwrap();
    assert_eq!(after, before);
    assert_eq!(countdown, seconds);
    assert_eq!(early, seconds, "human time must use a full second");
    assert_eq!(full_tick, seconds - 1);
}

#[tokio::test]
async fn the_last_deal_interval_cannot_spend_the_bottom_windows_first_second() {
    let mut table = table(TractorPhase::Deal);
    table.configs.insert(KEY_DEAL_TIME.to_owned(), 1);
    {
        let mut state = table.state.lock().unwrap();
        state.round_index = 1;
        state.hands = HashMap::from([
            (0, Vec::new()),
            (1, vec![4, 5]),
            (2, vec![6, 7]),
            (3, vec![8, 9]),
        ]);
        state.deal_queue = std::collections::VecDeque::from([(0, 3)]);
        state.total_deal_count = 1;
        state.bottom_cards = vec![10, 11];
    }
    let common = table.common.clone();
    let state = table.state.clone();
    let running = table.run();
    tokio::pin!(running);
    assert!(poll!(&mut running).is_pending());
    assert_eq!(state.lock().unwrap().phase, TractorPhase::Bury);
    assert_eq!(common.lock().unwrap().turn_countdown, 90);
    for _ in 0..3 {
        tokio::time::sleep(Duration::from_millis(110)).await;
        assert!(poll!(&mut running).is_pending());
    }
    let early = common.lock().unwrap().turn_countdown;
    for _ in 0..7 {
        tokio::time::sleep(Duration::from_millis(110)).await;
        assert!(poll!(&mut running).is_pending());
    }
    let full_tick = common.lock().unwrap().turn_countdown;
    common.lock().unwrap().request_stop();
    tokio::time::timeout(Duration::from_secs(2), &mut running)
        .await
        .unwrap();
    assert_eq!(
        early, 90,
        "the short dealing delay cannot consume a human second"
    );
    assert_eq!(full_tick, 89);
}
