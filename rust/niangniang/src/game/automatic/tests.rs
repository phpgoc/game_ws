use super::super::tests::{request, response};
use super::*;
use serde_json::json;
use tokio::sync::oneshot;

mod pruned_failure;

struct Fixture {
    active: ActiveRoom,
    handler: NiangniangHandler,
}

impl Fixture {
    fn new() -> Self {
        Self::with_player_count(4)
    }

    fn with_player_count(count: u64) -> Self {
        let mut handler = NiangniangHandler::default();
        let mut service = RoomService::default();
        for (key, owner) in [("primary", 1), ("other", 11)] {
            for session in owner..owner + count {
                let joined = request(
                    &mut handler,
                    &mut service,
                    session,
                    Routes::JOIN as i32,
                    json!({"name":format!("p{session}"),"password":key,"game_id":13}),
                );
                assert!(response(
                    &joined,
                    Routes::JOIN as i32,
                    WsResponseCode::JOINED
                ));
                if session == owner && count != 4 {
                    let configured = request(
                        &mut handler,
                        &mut service,
                        owner,
                        Routes::SETTING as i32,
                        json!({"current_configs": {"player_count": count}}),
                    );
                    assert!(response(
                        &configured,
                        Routes::SETTING as i32,
                        WsResponseCode::OK
                    ));
                }
            }
            let started = request(
                &mut handler,
                &mut service,
                owner,
                Routes::START as i32,
                json!({}),
            );
            assert!(response(&started, Routes::START as i32, WsResponseCode::OK));
        }
        request(
            &mut handler,
            &mut service,
            1,
            Routes::AWAY as i32,
            json!({}),
        );
        let active = ActiveRoom {
            key: "primary".into(),
            common: service.room_common_state("primary").unwrap(),
            round: handler.state("primary").unwrap(),
            service: Arc::new(AsyncMutex::new(service)),
            senders: Arc::default(),
            states: Arc::clone(&handler.states),
        };
        Self { active, handler }
    }

    fn turn(&self) -> AutomaticTurn {
        self.active
            .round
            .lock()
            .unwrap()
            .core
            .prepare_automatic_turn()
            .unwrap()
    }

    fn hand(&self) -> Vec<i32> {
        self.active.round.lock().unwrap().core.state_for(0).hand
    }
}

#[cfg(feature = "official")]
#[tokio::test]
async fn expired_human_turn_rejects_late_input_and_plays_once() {
    for member in [false, true] {
        let mut fixture = Fixture::with_player_count(if member { 6 } else { 4 });
        let active = fixture.active.clone();
        let (position, hand) = {
            let mut round = active.round.lock().unwrap();
            let position = round.core.playing_position().unwrap();
            let mut common = active.common.lock().unwrap();
            common.clear_away_position(position);
            common.set_member_position(position, member);
            round.clock.sync(
                &common,
                Some(position),
                tokio::time::Instant::now() - Duration::from_secs(31),
            );
            (position, round.core.state_for(position).hand)
        };
        {
            let mut service = active.service.lock().await;
            let late = request(
                &mut fixture.handler,
                &mut service,
                position as u64 + 1,
                NiangniangRoutes::ACTION as i32,
                json!({"action": NiangniangAction::Play { cards: vec![hand[0]] }}),
            );
            assert!(response(
                &late,
                NiangniangRoutes::ACTION as i32,
                WsResponseCode::NOT_IN_RANGE
            ));
            assert_eq!(
                active.round.lock().unwrap().core.state_for(position).hand,
                hand
            );
        }
        let (sender, mut events, _) = ws_common::session_sender_channel(32);
        active
            .senders
            .lock()
            .await
            .insert(position as u64 + 1, sender);
        let slots = Arc::new(Semaphore::new(1));
        let task = tokio::spawn(active.clone().run(slots, AutomaticTurn::calculate));
        tokio::time::timeout(Duration::from_secs(5), async {
            let first = events.recv().await.unwrap();
            let event: serde_json::Value = serde_json::from_str(first.to_text().unwrap()).unwrap();
            assert_eq!(event["code"], WsCode::AWAY as i32);
            assert_eq!(event["data"]["position"], position);
            assert_eq!(event["data"]["is_ai_takeover"], member);
            loop {
                let frame = events.recv().await.unwrap();
                let event: serde_json::Value =
                    serde_json::from_str(frame.to_text().unwrap()).unwrap();
                assert_eq!(event["code"], NiangniangWsCode::STATE as i32);
                if event["data"]["current_position"] != position {
                    assert!(event["data"]["hand"].as_array().unwrap().len() < hand.len());
                    break;
                }
            }
        })
        .await
        .unwrap();
        active.common.lock().unwrap().request_stop();
        tokio::time::timeout(Duration::from_secs(3), task)
            .await
            .unwrap()
            .unwrap();
    }
}

#[tokio::test]
async fn slow_worker_keeps_other_rooms_responsive_and_cannot_touch_replacement() {
    let mut fixture = Fixture::new();
    let active = fixture.active.clone();
    let before = fixture.hand();
    let old_turn = fixture.turn();
    let slots = Arc::new(Semaphore::new(1));
    let (started, entered) = oneshot::channel();
    let (release, blocked) = std::sync::mpsc::channel();
    let barrier = Arc::new(Mutex::new(Some((started, blocked))));
    let calculate = move |turn: &AutomaticTurn| {
        if let Some((started, blocked)) = barrier.lock().unwrap().take() {
            started.send(()).unwrap();
            blocked.recv_timeout(Duration::from_secs(5)).unwrap();
        }
        turn.calculate()
    };
    let task = tokio::spawn(active.clone().run(slots.clone(), calculate));
    tokio::time::timeout(Duration::from_secs(2), entered)
        .await
        .unwrap()
        .unwrap();
    assert!(active.round.try_lock().is_ok());
    assert!(active.common.try_lock().is_ok());
    let replacement = {
        let mut service = tokio::time::timeout(Duration::from_secs(1), active.service.lock())
            .await
            .unwrap();
        let other = fixture.handler.state("other").unwrap();
        let card = other.lock().unwrap().core.state_for(0).hand[0];
        let played = request(
            &mut fixture.handler,
            &mut service,
            11,
            NiangniangRoutes::ACTION as i32,
            json!({"action": NiangniangAction::Play { cards: vec![card] }}),
        );
        assert!(response(
            &played,
            NiangniangRoutes::ACTION as i32,
            WsResponseCode::OK
        ));

        let quit = request(
            &mut fixture.handler,
            &mut service,
            2,
            Routes::QUIT as i32,
            json!({}),
        );
        assert!(response(&quit, Routes::QUIT as i32, WsResponseCode::OK));
        let joined = request(
            &mut fixture.handler,
            &mut service,
            5,
            Routes::JOIN as i32,
            json!({"name":"replacement","password":"primary","game_id":13}),
        );
        assert!(response(
            &joined,
            Routes::JOIN as i32,
            WsResponseCode::JOINED
        ));
        let started = request(
            &mut fixture.handler,
            &mut service,
            1,
            Routes::START as i32,
            json!({}),
        );
        assert!(response(&started, Routes::START as i32, WsResponseCode::OK));
        fixture.handler.state("primary").unwrap()
    };
    let replacement_snapshot = replacement.lock().unwrap().core.state_for(0);
    assert!(!Arc::ptr_eq(&replacement, &active.round));
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(slots.available_permits(), 0, "取消等待后线程仍占用许可");
    assert!(
        !active
            .apply_action(old_turn.token, old_turn.calculate())
            .await
    );
    release.send(()).unwrap();
    let _permit = tokio::time::timeout(Duration::from_secs(2), slots.acquire())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(fixture.hand(), before);
    assert!(Arc::ptr_eq(
        &replacement,
        &fixture.handler.state("primary").unwrap()
    ));
    assert_eq!(
        replacement.lock().unwrap().core.state_for(0),
        replacement_snapshot
    );
}

#[tokio::test]
async fn prepared_action_is_obsolete_after_pause_and_control_round_trips() {
    let mut fixture = Fixture::new();
    let active = fixture.active.clone();
    let before = fixture.hand();
    let slots = Arc::new(Semaphore::new(1));
    for (invalidate, restore) in [
        (Routes::PAUSE, Routes::RESUME),
        (Routes::BACK, Routes::AWAY),
    ] {
        let turn = fixture.turn();
        let token = turn.token;
        let action = active
            .prepare_action(turn, slots.clone(), AutomaticTurn::calculate)
            .await
            .unwrap();
        {
            let mut service = active.service.lock().await;
            request(
                &mut fixture.handler,
                &mut service,
                1,
                invalidate as i32,
                json!({}),
            );
        }
        assert!(!active.is_current(token).await);
        {
            let mut service = active.service.lock().await;
            request(
                &mut fixture.handler,
                &mut service,
                1,
                restore as i32,
                json!({}),
            );
        }
        assert!(active.is_current(fixture.turn().token).await);
        assert!(!active.apply_action(token, action).await);
        assert_eq!(fixture.hand(), before);
    }
    let turn = fixture.turn();
    let token = turn.token;
    let action = active
        .prepare_action(turn, slots, AutomaticTurn::calculate)
        .await
        .unwrap();
    assert!(active.apply_action(token, action).await);
    assert!(fixture.hand().len() < before.len());
}

#[tokio::test]
async fn invalid_or_panicking_worker_uses_the_same_legal_fallback() {
    let fixture = Fixture::new();
    let active = &fixture.active;
    let turn = fixture.turn();
    let token = turn.token;
    let fallback = turn.fallback();
    let slots = Arc::new(Semaphore::new(1));
    let invalid = active
        .prepare_action(turn, slots.clone(), |_| NiangniangAction::Play {
            cards: vec![-1],
        })
        .await
        .unwrap();
    assert_eq!(invalid, fallback);
    let recovered = active
        .prepare_action(fixture.turn(), slots, |_| {
            panic!("simulated strategy panic")
        })
        .await
        .unwrap();
    assert_eq!(recovered, fallback);
    assert!(active.apply_action(token, recovered).await);
    assert!(!active.apply_action(token, invalid).await);
}

#[tokio::test]
async fn saturated_calculation_pool_uses_the_legal_action_for_the_current_turn() {
    let fixture = Fixture::new();
    let turn = fixture.turn();
    let token = turn.token;
    let fallback = turn.fallback();
    let slots = Arc::new(Semaphore::new(1));
    let permit = slots.acquire().await.unwrap();
    let action = tokio::time::timeout(
        Duration::from_secs(4),
        fixture.active.prepare_action(turn, slots.clone(), |_| {
            panic!("calculation must not run without a slot")
        }),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(action, fallback);
    assert!(fixture.active.apply_action(token, action).await);
    drop(permit);
}
