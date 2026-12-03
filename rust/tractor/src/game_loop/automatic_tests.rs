use super::super::coverage_tests::{ROOM_KEY, join_request};
use super::{tests::running, *};
use share_type_public::{GameId, Routes};
use tokio::{sync::oneshot, task::JoinHandle, time::timeout};
use ws_common::{ClientRequest, session_sender_channel};

const TEST_TIMEOUT: Duration = Duration::from_secs(3);

fn table(phase: TractorPhase) -> Arc<Loop> {
    let table = running(phase);
    {
        let mut state = table.state.lock().unwrap();
        state.hands = HashMap::from([
            (0, vec![2, 3, 4]),
            (1, vec![14]),
            (2, vec![27]),
            (3, vec![40]),
        ]);
        state.round_index = 1;
        let mut base = state.base.lock().unwrap();
        base.set_member_position(0, true);
        base.mark_away(0);
        base.mark_ai_takeover_position(0);
    }
    Arc::new(table)
}

async fn blocked_worker(
    table: Arc<Loop>,
    slots: Arc<Semaphore>,
    calculate: impl FnOnce(automatic::Turn, TractorGameState) -> Option<automatic::Action>
    + Send
    + 'static,
) -> (oneshot::Sender<()>, JoinHandle<Step>) {
    let (started, wait_started) = oneshot::channel();
    let (release, wait_release) = oneshot::channel();
    let worker = tokio::spawn(async move {
        table
            .step_with_automatic(slots, move |turn, state| {
                started.send(()).unwrap();
                wait_release.blocking_recv().unwrap();
                calculate(turn, state)
            })
            .await
    });
    timeout(TEST_TIMEOUT, wait_started).await.unwrap().unwrap();
    (release, worker)
}

fn frame(frame: tokio_tungstenite::tungstenite::Message) -> Value {
    serde_json::from_str(frame.to_text().unwrap()).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slow_bury_and_play_release_live_locks_but_hold_service_lock_for_delivery() {
    for phase in [TractorPhase::Bury, TractorPhase::Play] {
        let table = table(phase);
        // Start from a member timeout so AWAY must be delivered before the action.
        table.common.lock().unwrap().clear_away();
        let (sender, mut receiver, _) = session_sender_channel(16);
        table.senders.lock().await.insert(1, sender);
        let (release, task) = blocked_worker(
            table.clone(),
            Arc::new(Semaphore::new(1)),
            move |_, state| {
                assert_eq!(state.active_positions(), vec![0, 1, 2, 3]);
                Some(automatic::Action {
                    trump: (phase == TractorPhase::Bury).then_some(TractorSuit::CLUB),
                    cards: if phase == TractorPhase::Bury {
                        vec![2, 3]
                    } else {
                        vec![2]
                    },
                })
            },
        )
        .await;
        let live_locks_free = timeout(Duration::from_secs(1), async {
            let _room = table.service.lock().await;
            table.state.try_lock().is_ok() && table.common.try_lock().is_ok()
        })
        .await
        .unwrap_or(false);
        let senders = table.senders.lock().await;
        release.send(()).unwrap();
        assert!(live_locks_free);
        timeout(TEST_TIMEOUT, async {
            while table.state.lock().unwrap().hands[&0].len() == 3 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(table.service.try_lock().is_err());
        assert!(receiver.try_recv().is_err());
        drop(senders);
        assert!(matches!(task.await.unwrap(), Step::Wait(_)));
        let away = frame(receiver.try_recv().unwrap());
        assert_eq!(away["code"], WsCode::AWAY as i32);
        assert_eq!(away["data"]["is_ai_takeover"], true);
        if phase == TractorPhase::Bury {
            assert_eq!(
                frame(receiver.try_recv().unwrap())["code"],
                TractorWsCode::TRUMP_DECLARED as i32
            );
            assert_eq!(
                frame(receiver.try_recv().unwrap())["code"],
                TractorWsCode::BOTTOM_BURIED as i32
            );
            assert_eq!(
                frame(receiver.try_recv().unwrap())["code"],
                TractorWsCode::HAND_UPDATED as i32
            );
        } else {
            let played = frame(receiver.try_recv().unwrap());
            assert_eq!(played["code"], WsCode::PLAY as i32);
            assert_eq!(played["data"]["cards"], serde_json::json!([2]));
        }
        assert_eq!(
            frame(receiver.try_recv().unwrap())["code"],
            WsCode::TABLE_SNAPSHOT as i32
        );
        assert!(receiver.try_recv().is_err());
    }
}

#[tokio::test]
async fn taking_back_control_cancels_bury_without_releasing_the_worker_permit() {
    let table = table(TractorPhase::Bury);
    let slots = Arc::new(Semaphore::new(1));
    let (release, task) =
        blocked_worker(table.clone(), slots.clone(), automatic::Turn::calculate).await;
    {
        let mut room = timeout(TEST_TIMEOUT, table.service.lock()).await.unwrap();
        let dispatch = room
            .handle_common_request(
                1,
                &ClientRequest {
                    route: Routes::BACK as i32,
                    data: Value::Null,
                },
                GameId::TRACTOR,
                crate::game_setting::build_tractor_settings,
            )
            .unwrap();
        assert!(dispatch.messages.iter().any(|message| {
            matches!(&message.payload, OutboundPayload::Event(event) if event.code == WsCode::BACK as i32)
        }));
    }
    assert!(matches!(
        timeout(TEST_TIMEOUT, task).await.unwrap().unwrap(),
        Step::Wait(_)
    ));
    assert_eq!(slots.available_permits(), 0);
    release.send(()).unwrap();
    let _permit = timeout(TEST_TIMEOUT, slots.acquire())
        .await
        .unwrap()
        .unwrap();
    let state = table.state.lock().unwrap();
    assert_eq!(state.hands[&0], vec![2, 3, 4]);
    assert!(state.rules.trump_suit.is_none());
    assert!(state.declaration.is_none());
    assert_eq!(state.phase, TractorPhase::Bury);
}

#[tokio::test]
async fn reconnect_and_room_replacement_discard_in_flight_play() {
    for replace in [false, true] {
        let table = table(TractorPhase::Play);
        let (sender, mut receiver, _) = session_sender_channel(16);
        table.senders.lock().await.insert(2, sender);
        let (release, task) = blocked_worker(table.clone(), Arc::new(Semaphore::new(1)), |_, _| {
            Some(automatic::Action {
                trump: None,
                cards: vec![2],
            })
        })
        .await;
        {
            let mut room = timeout(TEST_TIMEOUT, table.service.lock()).await.unwrap();
            if replace {
                let replacement = room.reset_room_common_state_for_new_game(ROOM_KEY).unwrap();
                assert!(!Arc::ptr_eq(&table.common, &replacement));
            } else {
                let mut join = join_request("u1");
                let joined = room
                    .handle_common_request(
                        1,
                        &join,
                        GameId::TRACTOR,
                        crate::game_setting::build_tractor_settings,
                    )
                    .unwrap();
                for item in joined.messages {
                    if item.recipient == 1
                        && let ws_common::OutboundPayload::Response(
                            ws_common::RequestResponse::WithData(response),
                        ) = item.payload
                        && let Some(token) = response.data.get("rejoin_token")
                    {
                        join.data["rejoin_token"] = token.clone();
                    }
                }
                room.disconnect(1);
                room.handle_common_request(
                    5,
                    &join,
                    GameId::TRACTOR,
                    crate::game_setting::build_tractor_settings,
                )
                .unwrap();
                assert_eq!(room.session_position(5), Some(0));
                assert_eq!(table.common.lock().unwrap().players[&0].0, 5);
            }
        }
        release.send(()).unwrap();
        assert!(matches!(
            timeout(TEST_TIMEOUT, task).await.unwrap().unwrap(),
            Step::Wait(_)
        ));
        assert!(table.state.lock().unwrap().current_trick.is_empty());
        assert_eq!(table.state.lock().unwrap().hands[&0], vec![2, 3, 4]);
        assert!(receiver.try_recv().is_err());
    }
}

#[tokio::test]
async fn failed_workers_and_invalid_results_use_legal_fallbacks() {
    let bury = table(TractorPhase::Bury);
    bury.step_with_automatic(Arc::new(Semaphore::new(1)), |_, _| {
        panic!("test worker failure")
    })
    .await;
    {
        let state = bury.state.lock().unwrap();
        assert_eq!(state.phase, TractorPhase::Play);
        assert_eq!(state.bottom_cards.len(), 2);
        assert_eq!(state.hands[&0].len(), 1);
        assert_eq!(state.rules.trump_suit, Some(TractorSuit::SPADE));
    }
    let play = table(TractorPhase::Play);
    play.step_with_automatic(Arc::new(Semaphore::new(1)), |_, _| {
        Some(automatic::Action {
            trump: None,
            cards: vec![54],
        })
    })
    .await;
    let state = play.state.lock().unwrap();
    assert_eq!(state.current_trick[0].cards, vec![2]);
    assert_eq!(state.hands[&0], vec![3, 4]);
}

#[tokio::test]
async fn failed_bury_does_not_leave_an_unannounced_trump_selection() {
    let table = table(TractorPhase::Bury);
    table.state.lock().unwrap().hands.insert(0, vec![2]);
    let (sender, mut receiver, _) = session_sender_channel(16);
    table.senders.lock().await.insert(1, sender);
    table.step().await;
    let state = table.state.lock().unwrap();
    assert_eq!(state.phase, TractorPhase::Bury);
    assert_eq!(state.hands[&0], vec![2]);
    assert!(state.rules.trump_suit.is_none());
    assert!(state.declaration.is_none());
    assert!(receiver.try_recv().is_err());
}

#[tokio::test]
async fn unavailable_calculation_slots_still_advance_the_turn() {
    for closed in [false, true] {
        let table = table(TractorPhase::Play);
        let slots = Arc::new(Semaphore::new(1));
        let permit = slots.acquire().await.unwrap();
        if closed {
            slots.close();
        }
        let invoked = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let step = timeout(
            Duration::from_secs(5),
            table.step_with_automatic(slots.clone(), {
                let invoked = invoked.clone();
                move |_, _| {
                    invoked.store(true, std::sync::atomic::Ordering::Relaxed);
                    None
                }
            }),
        )
        .await
        .unwrap();
        assert!(matches!(step, Step::Wait(_)));
        drop(permit);
        assert!(!invoked.load(std::sync::atomic::Ordering::Relaxed));
        let state = table.state.lock().unwrap();
        assert_eq!(state.current_trick.len(), 1);
        assert_eq!(state.current_trick[0].cards, vec![2]);
        assert_eq!(state.hands[&0], vec![3, 4]);
        assert_eq!(state.current_position, 1);
    }
}
