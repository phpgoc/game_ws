use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use share_type_public::{
    CommonEvent, GameId, Routes, TexasHoldEmAction, TexasHoldEmAutoStrategy, TexasHoldEmPhase,
    WsCode, WsJoinRequest,
    games::texas_hold_em::{
        WsTexasHoldEmAutoStrategyRequest, WsTexasHoldEmPlayRequest, WsTexasHoldEmSettlementEvent,
    },
};
use ws_common::{
    ClientRequest, CommonGameState, Delivery, Dispatch, GameHandler, OutboundPayload, RoomService,
    session_sender_channel,
};

use super::{HoldemGameHandler, HoldemGameState, STANDARD_TEXAS, apply_action, settle_hand};

fn new_state() -> HoldemGameState {
    let common = Arc::new(Mutex::new(CommonGameState::new()));
    {
        let mut common = common.lock().unwrap();
        common.add_player(0, 1, "p0");
        common.add_player(1, 2, "p1");
    }
    let mut state = HoldemGameState::from_common_with_variant(common, STANDARD_TEXAS);
    state.hand_players = HashMap::from([(0, "p0".to_string()), (1, "p1".to_string())]);
    state.chips = HashMap::from([(0, 100), (1, 100)]);
    state.big_blind = 10;
    state.min_raise = 10;
    state.current_position = 0;
    state
}

fn request(action: TexasHoldEmAction, amount: i32) -> WsTexasHoldEmPlayRequest {
    WsTexasHoldEmPlayRequest { action, amount }
}

fn join_request(name: &str) -> ClientRequest {
    ClientRequest {
        route: Routes::JOIN as i32,
        data: serde_json::to_value(WsJoinRequest {
            request_id: None,
            rejoin_token: None,
            name: name.to_owned(),
            password: "room".to_owned(),
            game_id: GameId::TEXAS_HOLD_EM,
            session_id: String::new(),
            avatar_url: String::new(),
        })
        .expect("serialize join request"),
    }
}

#[test]
fn apply_action_covers_check_call_and_bet_validation() {
    let mut state = new_state();
    let check = apply_action(&mut state, 0, request(TexasHoldEmAction::CHECK, 0))
        .expect("check is legal with no call");
    assert_eq!(check.action, TexasHoldEmAction::CHECK);
    assert!(state.acted.contains(&0));

    state.current_bet = 10;
    assert!(apply_action(&mut state, 0, request(TexasHoldEmAction::CHECK, 0)).is_none());
    let call = apply_action(&mut state, 0, request(TexasHoldEmAction::CALL, 0))
        .expect("call matches the current bet");
    assert_eq!(call.amount, 10);
    assert_eq!(state.pot, 10);
    assert!(apply_action(&mut state, 0, request(TexasHoldEmAction::CALL, 0)).is_none());

    state.current_bet = 0;
    state.acted.clear();
    state.round_bets.clear();
    state.contributions.clear();
    state.chips.insert(0, 100);
    state.pot = 0;
    assert!(apply_action(&mut state, 0, request(TexasHoldEmAction::BET, 9)).is_none());
    let bet = apply_action(&mut state, 0, request(TexasHoldEmAction::BET, 20))
        .expect("minimum opening bet is legal");
    assert_eq!(bet.amount, 20);
    assert_eq!(state.current_bet, 20);
    assert_eq!(state.min_raise, 20);
    assert!(apply_action(&mut state, 0, request(TexasHoldEmAction::BET, 20)).is_none());
}

#[test]
fn apply_action_covers_full_and_under_raise_paths() {
    let mut state = new_state();
    state.current_bet = 10;
    state.round_bets.insert(0, 10);
    state.acted.insert(1);
    assert!(apply_action(&mut state, 0, request(TexasHoldEmAction::RAISE, 9)).is_none());

    let raise = apply_action(&mut state, 0, request(TexasHoldEmAction::RAISE, 20))
        .expect("full raise is legal");
    assert_eq!(raise.amount, 20);
    assert_eq!(state.current_bet, 30);
    assert_eq!(state.min_raise, 20);
    assert_eq!(state.acted, [0].into_iter().collect());
    assert!(state.can_raise(1));

    let mut under_raise = new_state();
    under_raise.current_bet = 10;
    under_raise.min_raise = 10;
    under_raise.chips.insert(0, 15);
    under_raise.round_bets.insert(1, 10);
    under_raise.acted.insert(1);
    let all_in = apply_action(&mut under_raise, 0, request(TexasHoldEmAction::ALL_IN, 0))
        .expect("short all-in is still a legal action");
    assert!(all_in.all_in);
    assert_eq!(under_raise.current_bet, 15);
    assert!(under_raise.acted.contains(&1));
    assert!(!under_raise.can_raise(1));

    under_raise.chips.insert(1, 100);
    assert!(apply_action(&mut under_raise, 1, request(TexasHoldEmAction::RAISE, 10),).is_none());
    assert!(apply_action(&mut under_raise, 1, request(TexasHoldEmAction::ALL_IN, 0),).is_none());
    let call = apply_action(&mut under_raise, 1, request(TexasHoldEmAction::CALL, 0))
        .expect("a player may still call an insufficient all-in raise");
    assert_eq!(call.amount, 5);

    let mut cumulative = new_state();
    cumulative.current_bet = 20;
    cumulative.min_raise = 10;
    cumulative.round_bets.insert(1, 10);
    cumulative.acted.insert(1);
    assert!(cumulative.can_raise(1));

    let mut full_all_in = new_state();
    full_all_in.current_bet = 10;
    full_all_in.min_raise = 10;
    full_all_in.chips.insert(0, 25);
    full_all_in.acted.insert(1);
    apply_action(&mut full_all_in, 0, request(TexasHoldEmAction::ALL_IN, 0))
        .expect("full all-in is legal");
    assert_eq!(full_all_in.current_bet, 25);
    assert_eq!(full_all_in.min_raise, 15);
    assert_eq!(full_all_in.acted, [0].into_iter().collect());

    let mut empty = new_state();
    empty.chips.insert(0, 0);
    assert!(apply_action(&mut empty, 0, request(TexasHoldEmAction::ALL_IN, 0)).is_none());

    let mut checked_before_short_open = new_state();
    checked_before_short_open
        .hand_players
        .insert(2, "p2".into());
    checked_before_short_open.chips.insert(2, 100);
    apply_action(
        &mut checked_before_short_open,
        1,
        request(TexasHoldEmAction::CHECK, 0),
    )
    .expect("checking before an opening bet is legal");
    checked_before_short_open.chips.insert(0, 5);
    apply_action(
        &mut checked_before_short_open,
        0,
        request(TexasHoldEmAction::ALL_IN, 0),
    )
    .expect("a short opening all-in is legal");
    assert_eq!(checked_before_short_open.current_bet, 5);
    assert!(checked_before_short_open.can_raise(1));
    apply_action(
        &mut checked_before_short_open,
        1,
        request(TexasHoldEmAction::RAISE, 10),
    )
    .expect("a prior check does not close raising against a new opening bet");
    assert_eq!(checked_before_short_open.current_bet, 15);
}

#[test]
fn each_seat_can_increase_the_bet_once_per_street() {
    use TexasHoldEmAction::{ALL_IN, BET, CALL, CHECK, RAISE};

    let mut state = new_state();
    state.phase = TexasHoldEmPhase::Flop;
    state.hand_players.insert(2, "p2".into());
    state.chips.insert(2, 100);

    apply_action(&mut state, 0, request(CHECK, 0)).unwrap();
    apply_action(&mut state, 1, request(BET, 20)).unwrap();
    apply_action(&mut state, 2, request(CALL, 0)).unwrap();
    apply_action(&mut state, 0, request(RAISE, 20)).unwrap();
    assert_eq!(state.current_bet, 40);
    assert!(!state.is_round_complete());
    assert!(!state.can_raise(1));
    assert!(apply_action(&mut state, 1, request(RAISE, 20)).is_none());
    assert!(apply_action(&mut state, 1, request(ALL_IN, 0)).is_none());
    assert_eq!(state.call_amount(1), 20);
    apply_action(&mut state, 1, request(CALL, 0)).unwrap();

    // The earlier call did not use seat 2's raise. Both prior raisers now owe 20.
    apply_action(&mut state, 2, request(RAISE, 20)).unwrap();
    for seat in [0, 1] {
        assert!(!state.can_raise(seat));
        assert!(apply_action(&mut state, seat, request(RAISE, 20)).is_none());
        assert_eq!(state.call_amount(seat), 20);
        apply_action(&mut state, seat, request(CALL, 0)).unwrap();
    }
    assert!(state.is_round_complete());
    assert_eq!(state.pot, 180);
    assert_eq!(state.reveal_next_phase(), TexasHoldEmPhase::Turn);
    assert!((0..3).all(|seat| state.can_raise(seat)));
    apply_action(&mut state, 1, request(BET, 20)).unwrap();
    apply_action(&mut state, 2, request(RAISE, 20)).unwrap();
    apply_action(&mut state, 0, request(CALL, 0)).unwrap();
    // An all-in that only matches the bet is still legal.
    let call = apply_action(&mut state, 1, request(ALL_IN, 0)).unwrap();
    assert_eq!(call.amount, 20);
    assert!(state.is_round_complete());
}

#[test]
fn blinds_preserve_the_raise_and_new_hands_reset_it() {
    use TexasHoldEmAction::{CALL, RAISE};

    let mut state = new_state();
    for _ in 0..2 {
        state.deal_new_hand(100, 5, 10, 0, &HashMap::new()).unwrap();
        let small = state.small_blind_position;
        let big = state.big_blind_position;
        apply_action(&mut state, small, request(CALL, 0)).unwrap();
        apply_action(&mut state, big, request(RAISE, 10)).unwrap();
        apply_action(&mut state, small, request(RAISE, 10)).unwrap();
        assert!(!state.can_raise(big));
        apply_action(&mut state, big, request(CALL, 0)).unwrap();
        assert!(state.is_round_complete());
    }
}

#[test]
fn actions_reject_unfunded_bets_and_raises_that_do_not_cover_the_call() {
    let mut unfunded_bet = new_state();
    unfunded_bet.chips.insert(0, 0);
    assert!(apply_action(&mut unfunded_bet, 0, request(TexasHoldEmAction::BET, 10)).is_none());

    let mut short_raise = new_state();
    short_raise.current_bet = 10;
    short_raise.chips.insert(0, 5);
    assert!(apply_action(&mut short_raise, 0, request(TexasHoldEmAction::RAISE, 10)).is_none());
    assert_eq!(short_raise.chip_count(0), 5);
    assert_eq!(short_raise.pot, 0);
}

#[test]
fn heads_up_all_in_only_contests_the_matched_stack_in_either_order() {
    for opener in [0, 1] {
        let mut state = new_state();
        state.phase = TexasHoldEmPhase::River;
        state.public_cards = vec![1, 16, 32, 47, 10];
        state.hands = HashMap::from([(0, vec![12, 11]), (1, vec![13, 26])]);
        state.chips = HashMap::from([(0, 5000), (1, 2000)]);
        state.starting_chips = state.chips.clone();
        let caller = 1 - opener;
        state.commit(caller, 100);
        state.current_bet = 100;
        apply_action(&mut state, opener, request(TexasHoldEmAction::ALL_IN, 0)).unwrap();
        assert_eq!(state.call_amount(caller), 1900);
        assert!(!state.can_raise(caller));
        let call = apply_action(&mut state, caller, request(TexasHoldEmAction::CALL, 0)).unwrap();
        assert_eq!(call.amount, 1900);
        assert_eq!(call.all_in, caller == 1);
        assert!(state.is_round_complete());

        let handle = Arc::new(Mutex::new(state));
        let result = settle_hand(&handle);
        assert_eq!(result.winners, vec![1]);
        assert_eq!(result.pot, 4000);
        assert_eq!(result.players[0].chips, 3000);
        assert_eq!(result.players[1].chips, 4000);
        assert_eq!(result.players[0].chip_delta, -2000);
        assert_eq!(result.players[1].chip_delta, 2000);
        let state = handle.lock().unwrap();
        assert_eq!(state.contributions.values().sum::<i32>(), result.pot);
    }
}

#[test]
fn unmatched_excess_is_refunded_after_main_and_side_pots() {
    let mut state = new_state();
    state.phase = TexasHoldEmPhase::River;
    state.hand_players.insert(2, "p2".into());
    state.public_cards = vec![1, 16, 32, 47, 10];
    state.hands = HashMap::from([(0, vec![13, 26]), (1, vec![12, 25]), (2, vec![11, 24])]);
    state.chips = HashMap::from([(0, 2000), (1, 5000), (2, 8000)]);
    state.starting_chips = state.chips.clone();
    for seat in [2, 0, 1] {
        apply_action(&mut state, seat, request(TexasHoldEmAction::ALL_IN, 0)).unwrap();
    }
    let result = settle_hand(&Arc::new(Mutex::new(state)));
    assert_eq!(result.pot, 12000);
    assert_eq!(result.winners, vec![0, 1]);
    assert_eq!(result.players[0].chips, 6000);
    assert_eq!(result.players[1].chips, 6000);
    assert_eq!(result.players[2].chips, 3000);
}

#[test]
fn settlement_returns_excess_when_every_contributor_folded() {
    let mut state = new_state();
    state.phase = TexasHoldEmPhase::River;
    state.hand_players = HashMap::from([(0, "p0".to_string()), (1, "p1".to_string())]);
    state.contributions = HashMap::from([(0, 6), (1, 5)]);
    state.chips = HashMap::from([(0, 0), (1, 0)]);
    state.folded.extend([0, 1]);
    state.pot = 11;
    let handle = Arc::new(Mutex::new(state));

    let settlement = settle_hand(&handle);
    let state = handle.lock().unwrap();
    assert!(settlement.winners.is_empty());
    assert_eq!(state.phase, TexasHoldEmPhase::Settlement);
    assert_eq!(state.chip_count(0), 6);
    assert_eq!(state.chip_count(1), 5);
}

#[test]
fn settlement_keeps_an_unresolved_pot_without_a_five_card_winner() {
    let mut state = new_state();
    state.contributions = HashMap::from([(0, 10), (1, 10)]);
    state.chips = HashMap::from([(0, 0), (1, 0)]);
    state.pot = 20;
    let handle = Arc::new(Mutex::new(state));

    let settlement = settle_hand(&handle);
    assert!(settlement.winners.is_empty());
    assert_eq!(settlement.pot, 20);
}

#[test]
fn game_request_guards_return_errors_for_unknown_sessions() {
    let handler = HoldemGameHandler::default();
    let mut room = RoomService::default();

    let auto = handler.handle_auto_strategy(&mut room, 99, serde_json::json!(null));
    let play = handler.handle_play(&mut room, 99, serde_json::json!(null));
    let start = handler.handle_start(&mut room, 99);

    assert_eq!(auto.messages.len(), 1);
    assert_eq!(play.messages.len(), 1);
    assert_eq!(start.messages.len(), 1);
    assert!(!room.room_exists("room"));
}

#[test]
fn room_request_handlers_validate_payloads_permissions_and_active_hands() {
    let handler = HoldemGameHandler::default();
    let mut room = RoomService::default();
    let _ = room.handle_common_request(1, &join_request("owner"), GameId::TEXAS_HOLD_EM, || {
        handler.build_room_settings()
    });

    let invalid_auto = handler.handle_auto_strategy(&mut room, 1, serde_json::json!(null));
    assert_eq!(invalid_auto.messages.len(), 1);

    let strategy = serde_json::to_value(WsTexasHoldEmAutoStrategyRequest {
        strategy: TexasHoldEmAutoStrategy::CHECK_CALL,
    })
    .expect("serialize strategy request");
    let saved_auto = handler.handle_auto_strategy(&mut room, 1, strategy);
    assert_eq!(saved_auto.messages.len(), 1);
    assert_eq!(
        handler.auto_strategies.lock().expect("strategy lock")
            [&room.room_identity("room").unwrap()][&0],
        TexasHoldEmAutoStrategy::CHECK_CALL
    );

    let play =
        serde_json::to_value(request(TexasHoldEmAction::CHECK, 0)).expect("serialize play request");
    assert_eq!(handler.handle_play(&mut room, 1, play).messages.len(), 1);

    let _ = room.handle_common_request(2, &join_request("guest"), GameId::TEXAS_HOLD_EM, || {
        handler.build_room_settings()
    });
    assert_eq!(handler.handle_start(&mut room, 2).messages.len(), 1);
}

#[test]
fn auto_tick_counts_down_a_human_turn_then_marks_the_seat_away() {
    let handler = HoldemGameHandler::default();
    let mut room = RoomService::default();
    for (session_id, name) in [(1, "owner"), (2, "guest")] {
        let _ = room.handle_common_request(
            session_id,
            &join_request(name),
            GameId::TEXAS_HOLD_EM,
            || handler.build_room_settings(),
        );
    }
    let _ = handler.handle_start(&mut room, 1);
    let state = handler.state("room").expect("started holdem state");
    let position = {
        let mut locked = state.lock().expect("holdem state lock");
        locked.set_turn_countdown(1);
        locked.current_position
    };

    let mut countdown_dispatch = Dispatch::default();
    handler.auto_tick(&mut room, "room", &state, &mut countdown_dispatch);
    assert!(countdown_dispatch.messages.iter().any(|message| {
        matches!(
            &message.payload,
            OutboundPayload::Event(event) if event.code == WsCode::CHANGE_DEAL as i32
        )
    }));
    assert_eq!(state.lock().expect("holdem state lock").turn_countdown(), 0);

    let mut timeout_dispatch = Dispatch::default();
    handler.auto_tick(&mut room, "room", &state, &mut timeout_dispatch);
    assert!(
        state
            .lock()
            .expect("holdem state lock")
            .base
            .lock()
            .expect("common state lock")
            .is_away(position)
    );
    assert!(timeout_dispatch.messages.iter().any(|message| {
        matches!(
            &message.payload,
            OutboundPayload::Event(event) if event.code == WsCode::AWAY as i32
        )
    }));
}

#[test]
fn active_room_state_rejects_new_seats_during_a_hand() {
    let common = Arc::new(Mutex::new(CommonGameState::default()));
    let room = super::ActiveHoldemRoomState {
        common: Arc::clone(&common),
        hand_positions: [0, 1].into_iter().collect(),
    };
    assert!(!ws_common::GameState::can_accept_players(&room));
    assert!(ws_common::GameState::can_join_players(&room));
    assert!(ws_common::GameState::position_reserved_for_join(&room, 1));
    assert!(!ws_common::GameState::position_reserved_for_join(&room, 2));
    assert!(Arc::ptr_eq(
        &common,
        &ws_common::GameState::shared_common_state(&room)
    ));
}

#[tokio::test]
async fn dispatch_delivery_serializes_and_sends_events_to_open_sessions() {
    let (sender, mut receiver, _disconnected) = session_sender_channel(1);
    let senders = Arc::new(tokio::sync::Mutex::new(HashMap::from([(1, sender)])));
    let mut dispatch = Dispatch::default();
    dispatch.messages.push(Delivery {
        recipient: 1,
        payload: OutboundPayload::Event(CommonEvent {
            code: WsCode::START as i32,
            data: serde_json::json!({"room": "room"}),
        }),
    });

    super::deliver_dispatch(dispatch, &senders).await;
    assert!(receiver.recv().await.expect("delivered frame").is_text());
}

#[test]
fn round_completion_settles_the_table_and_publishes_the_result() {
    let handler = HoldemGameHandler::default();
    let mut room = RoomService::default();
    for (session_id, name) in [(1, "owner"), (2, "guest")] {
        let _ = room.handle_common_request(
            session_id,
            &join_request(name),
            GameId::TEXAS_HOLD_EM,
            || handler.build_room_settings(),
        );
    }
    let _ = handler.handle_start(&mut room, 1);
    let state = handler.state("room").expect("started holdem state");
    {
        let mut locked = state.lock().expect("holdem state lock");
        locked.phase = TexasHoldEmPhase::River;
        locked.current_bet = 0;
        locked.round_bets.clear();
        locked.acted = locked.active_positions().into_iter().collect();
    }

    let mut dispatch = Dispatch::default();
    handler.advance_after_action("room", &mut room, &state, &mut dispatch);
    assert_eq!(
        state.lock().expect("holdem state lock").phase,
        TexasHoldEmPhase::Settlement
    );
    assert!(dispatch.messages.iter().any(|message| {
        matches!(
            &message.payload,
            OutboundPayload::Event(event) if event.code == WsCode::GAME_OVER as i32
        )
    }));
    let settlement = dispatch
        .messages
        .iter()
        .find_map(|message| match &message.payload {
            OutboundPayload::Event(event) if event.code == WsCode::GAME_OVER as i32 => {
                serde_json::from_value::<WsTexasHoldEmSettlementEvent>(event.data.clone()).ok()
            }
            _ => None,
        })
        .expect("settlement event");
    assert_eq!(settlement.next_hand_countdown, 5);
}

#[test]
fn table_start_falls_back_to_the_first_seat_when_the_previous_dealer_is_gone() {
    let handler = HoldemGameHandler::default();
    let mut room = RoomService::default();
    for (session_id, name) in [(1, "owner"), (2, "guest")] {
        let _ = room.handle_common_request(
            session_id,
            &join_request(name),
            GameId::TEXAS_HOLD_EM,
            || handler.build_room_settings(),
        );
    }
    handler
        .table_states
        .lock()
        .expect("table state lock")
        .entry(room.room_identity("room").unwrap())
        .or_default()
        .dealer_position = Some(9);

    let (dealer, _) = handler.prepare_table_for_start(&room, "room", 1000);
    assert_eq!(dealer, 0);
}

#[test]
fn next_hand_rebuys_busted_stacks_and_resets_a_replaced_seat() {
    let handler = HoldemGameHandler::default();
    let mut room = RoomService::default();
    for (session_id, name) in [(1, "owner"), (2, "guest")] {
        let _ = room.handle_common_request(
            session_id,
            &join_request(name),
            GameId::TEXAS_HOLD_EM,
            || handler.build_room_settings(),
        );
    }

    let _ = handler.prepare_table_for_start(&room, "room", 1000);
    {
        let mut tables = handler.table_states.lock().expect("table states lock");
        let table = tables
            .get_mut(&room.room_identity("room").unwrap())
            .expect("room table state");
        table.bankrolls.insert(0, 0);
        table.bankrolls.insert(1, 250);
        table.bankroll_owners.insert(1, "former-guest".to_owned());
    }

    let (_, bankrolls) = handler.prepare_table_for_start(&room, "room", 1000);
    assert_eq!(bankrolls.get(&0), Some(&1000));
    assert_eq!(bankrolls.get(&1), Some(&1000));
}

fn join_two_player_table(handler: &HoldemGameHandler, room: &mut RoomService, first: u64) {
    for (offset, name) in ["owner", "guest"].into_iter().enumerate() {
        let session = first + offset as u64;
        room.handle_common_request(session, &join_request(name), handler.game_id(), || {
            handler.build_room_settings()
        });
        assert_eq!(room.session_position(session), Some(offset));
    }
}

#[test]
fn all_variants_lock_the_same_starting_stack_for_late_joiners() {
    for variant in crate::poker_variant::POKER_VARIANTS {
        let handler = HoldemGameHandler::default();
        let mut room = RoomService::default();
        let join = |room: &mut RoomService, session, name| {
            let mut req = join_request(name);
            req.data["game_id"] = serde_json::json!(variant.game_id);
            room.handle_common_request(session, &req, variant.game_id, || {
                handler.build_room_settings()
            })
            .unwrap()
        };
        let settings = |chips| share_type_public::WsSettingPayload {
            current_configs: HashMap::from([("initial_chips".into(), chips)]),
        };
        join(&mut room, 1, "owner");
        handler.handle_start(&mut room, 1);
        room.update_room_settings(1, &settings(5000)).unwrap();
        join(&mut room, 2, "guest");
        handler.handle_start(&mut room, 1);
        let first = handler.state("room").unwrap();
        let current = {
            let game = first.lock().unwrap();
            assert_eq!(game.starting_chips, HashMap::from([(0, 5000), (1, 5000)]));
            game.current_position
        };

        let joined = join(&mut room, 3, "late");
        let response = joined
            .messages
            .iter()
            .filter(|message| message.recipient == 3)
            .find_map(|message| match &message.payload {
                OutboundPayload::Response(ws_common::RequestResponse::WithData(response)) => {
                    Some(&response.data)
                }
                _ => None,
            })
            .unwrap();
        let range = &response["param_descriptions"]["initial_chips"]["Range"];
        assert_eq!(range["min"], 5000);
        assert_eq!(range["max"], 5000);
        assert_eq!(response["current_configs"]["initial_chips"], 5000);
        assert!(!first.lock().unwrap().hands.contains_key(&2));

        handler.handle_play(
            &mut room,
            current as u64 + 1,
            serde_json::to_value(request(TexasHoldEmAction::FOLD, 0)).unwrap(),
        );
        let mut expected = first.lock().unwrap().chips.clone();
        expected.insert(2, 5000);
        handler.finish_settlement(&mut room, "room", &first);
        assert!(room.update_room_settings(1, &settings(3000)).is_err());
        let mut changed = room.room_configs("room").unwrap();
        changed.insert("initial_chips".into(), 3000);
        assert!(room.replace_room_configs("room", changed).is_err());
        let mut other = settings(5000);
        other.current_configs.insert("big_blind".into(), 20);
        room.update_room_settings(1, &other).unwrap();
        handler.handle_start(&mut room, 1);
        let second = handler.state("room").unwrap();
        let second = second.lock().unwrap();
        assert_eq!(second.big_blind, 20);
        assert_eq!(second.starting_chips, expected);
    }
}

#[test]
fn forced_all_in_blinds_run_out_the_board_without_a_turn() {
    for variant in crate::poker_variant::POKER_VARIANTS {
        assert_forced_all_in_blinds_run_out_the_board_without_a_turn(variant.game_id);
    }
}

fn assert_forced_all_in_blinds_run_out_the_board_without_a_turn(game_id: GameId) {
    let handler = HoldemGameHandler::default();
    let mut room = RoomService::default();
    for (session, name) in [(1, "owner"), (2, "guest")] {
        let mut join = join_request(name);
        join.data["game_id"] = serde_json::json!(game_id);
        room.handle_common_request(session, &join, game_id, || handler.build_room_settings());
    }
    room.update_room_settings(
        1,
        &share_type_public::WsSettingPayload {
            current_configs: HashMap::from([
                ("initial_chips".into(), 200),
                ("small_blind".into(), 200),
                ("big_blind".into(), 300),
            ]),
        },
    )
    .unwrap();

    let dispatch = handler.handle_start(&mut room, 1);
    let owner_events = dispatch
        .messages
        .iter()
        .filter_map(|message| match &message.payload {
            OutboundPayload::Event(event) if message.recipient == 1 => Some(event),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        owner_events
            .iter()
            .map(|event| event.code)
            .collect::<Vec<_>>(),
        vec![
            WsCode::START as i32,
            WsCode::DEAL as i32,
            WsCode::GAME_OVER as i32
        ],
    );
    let settlement: WsTexasHoldEmSettlementEvent =
        serde_json::from_value(owner_events.last().unwrap().data.clone()).unwrap();
    assert_eq!(settlement.public_cards.len(), 5);
    assert_eq!(settlement.pot, 400);
    assert_eq!(settlement.players.iter().map(|p| p.chips).sum::<i32>(), 400);
    assert!(!settlement.winners.is_empty());
    let active = handler.state("room").unwrap();
    assert_eq!(active.lock().unwrap().turn_countdown(), 0);
    for session in [1, 2] {
        let rejected = handler.handle_play(
            &mut room,
            session,
            serde_json::to_value(request(TexasHoldEmAction::CHECK, 0)).unwrap(),
        );
        assert_eq!(rejected.messages.len(), 1);
        assert!(matches!(
            &rejected.messages[0].payload,
            OutboundPayload::Response(ws_common::RequestResponse::WithoutData(response))
                if response.route == Routes::PLAY as i32
                    && matches!(response.code, share_type_public::WsResponseCode::NO_PERMISSION)
        ));
    }
    let mut pending = Dispatch::default();
    handler.auto_tick(&mut room, "room", &active, &mut pending);
    assert!(pending.messages.is_empty());
    assert_eq!(active.lock().unwrap().phase, TexasHoldEmPhase::Settlement);
}

#[test]
fn one_remaining_stack_gets_only_the_call_owed_before_showdown() {
    let handler = HoldemGameHandler::default();
    let mut room = RoomService::default();
    join_two_player_table(&handler, &mut room, 1);
    handler.prepare_table_for_start(&room, "room", 1000);
    {
        let mut tables = handler.table_states.lock().unwrap();
        let table = tables
            .get_mut(&room.room_identity("room").unwrap())
            .unwrap();
        table.bankrolls.insert(1, 7);
        table.dealer_position = None;
    }
    let started = handler.handle_start(&mut room, 1);
    let active = handler.state("room").unwrap();
    {
        let state = active.lock().unwrap();
        assert_eq!(state.phase, TexasHoldEmPhase::PreFlop);
        assert_eq!(state.current_position, 0);
        assert_eq!(state.call_amount(0), 2);
        assert!(!state.can_raise(0));
    }
    let turn: share_type_public::games::texas_hold_em::WsTexasHoldEmTurnEvent = started
        .messages
        .iter()
        .find_map(|message| match &message.payload {
            OutboundPayload::Event(event) if event.code == WsCode::CHANGE_DEAL as i32 => {
                Some(serde_json::from_value(event.data.clone()).unwrap())
            }
            _ => None,
        })
        .expect("the remaining stack receives a call-or-fold turn");
    assert_eq!(turn.position, 0);
    assert_eq!(turn.call_amount, 2);
    assert!(!turn.can_raise);
    for action in [
        TexasHoldEmAction::CHECK,
        TexasHoldEmAction::RAISE,
        TexasHoldEmAction::ALL_IN,
    ] {
        let rejected = handler.handle_play(
            &mut room,
            1,
            serde_json::to_value(request(action, 10)).unwrap(),
        );
        assert_eq!(rejected.messages.len(), 1);
        assert_eq!(active.lock().unwrap().pot, 12);
    }
    let called = handler.handle_play(
        &mut room,
        1,
        serde_json::to_value(request(TexasHoldEmAction::CALL, 0)).unwrap(),
    );
    assert!(!called.messages.iter().any(|message| matches!(
        &message.payload,
        OutboundPayload::Event(event) if event.code == WsCode::CHANGE_DEAL as i32
    )));
    let settlement: WsTexasHoldEmSettlementEvent = called
        .messages
        .iter()
        .find_map(|message| match &message.payload {
            OutboundPayload::Event(event) if event.code == WsCode::GAME_OVER as i32 => {
                Some(serde_json::from_value(event.data.clone()).unwrap())
            }
            _ => None,
        })
        .expect("the last call immediately settles the hand");
    assert_eq!(settlement.public_cards.len(), 5);
    assert_eq!(settlement.pot, 14);
    assert_eq!(active.lock().unwrap().turn_countdown(), 0);
    assert_eq!(
        settlement.players.iter().map(|p| p.chips).sum::<i32>(),
        1007
    );
}

#[test]
fn all_in_round_completion_preserves_live_side_pot_betting() {
    let mut state = new_state();
    state.phase = TexasHoldEmPhase::PreFlop;
    state.hand_players.insert(2, "p2".into());
    state.chips.insert(2, 100);
    state.chips.insert(0, 0);
    state.all_in.insert(0);
    state.current_bet = 10;
    state.round_bets = HashMap::from([(0, 7), (1, 7), (2, 7)]);

    // Two live stacks still owe the full blind and may build a side pot.
    assert_eq!(state.call_amount(1), 3);
    assert!(state.can_raise(1));
    assert!(!state.is_round_complete());
    state.round_bets.insert(1, 10);
    state.round_bets.insert(2, 10);
    state.acted.extend([1, 2]);
    assert!(state.is_round_complete());

    state.reveal_next_phase();
    assert_eq!(state.phase, TexasHoldEmPhase::Flop);
    assert!(!state.is_round_complete());
    assert!(state.can_raise(1));
    apply_action(&mut state, 1, request(TexasHoldEmAction::BET, 10))
        .expect("live stacks may bet into a side pot");
    assert_eq!(state.call_amount(2), 10);
    assert!(!state.is_round_complete());
}

#[test]
fn lone_stack_matches_only_live_all_ins_and_cannot_open_a_side_pot() {
    let mut state = new_state();
    state.phase = TexasHoldEmPhase::PreFlop;
    state.hand_players.insert(2, "p2".into());
    state.hand_players.insert(3, "p3".into());
    state.all_in.extend([1, 2]);
    state.folded.insert(3);
    state.chips.insert(1, 0);
    state.chips.insert(2, 0);
    state.current_bet = 20;
    state.round_bets = HashMap::from([(0, 5), (1, 7), (2, 12), (3, 20)]);

    assert_eq!(state.call_amount(0), 7);
    assert!(!state.is_round_complete());
    assert!(!state.can_raise(0));
    let called = apply_action(&mut state, 0, request(TexasHoldEmAction::CALL, 0))
        .expect("the sole stack must still match the largest live all-in");
    assert_eq!(called.amount, 7);
    assert!(state.is_round_complete());

    state.reveal_next_phase();
    assert!(state.is_round_complete());
    for action in [TexasHoldEmAction::BET, TexasHoldEmAction::ALL_IN] {
        let before = (state.chip_count(0), state.pot, state.bet_of(0));
        assert!(apply_action(&mut state, 0, request(action, 10)).is_none());
        assert_eq!((state.chip_count(0), state.pot, state.bet_of(0)), before);
    }
}

#[test]
fn last_betting_stack_can_fold_or_make_a_short_all_in_call() {
    for action in [TexasHoldEmAction::FOLD, TexasHoldEmAction::ALL_IN] {
        let mut state = new_state();
        state.phase = TexasHoldEmPhase::PreFlop;
        state.current_bet = 10;
        state.chips.insert(0, 3);
        state.chips.insert(1, 0);
        state.round_bets.insert(1, 10);
        state.all_in.insert(1);
        assert!(!state.is_round_complete());

        let event = apply_action(&mut state, 0, request(action, 0))
            .expect("an outstanding call still permits folding or a short all-in");
        assert!(state.is_round_complete());
        if action == TexasHoldEmAction::FOLD {
            assert!(event.folded);
            assert_eq!(state.chip_count(0), 3);
            assert!(state.is_hand_over_by_folds());
        } else {
            assert!(event.all_in);
            assert_eq!(event.amount, 3);
            assert_eq!(state.chip_count(0), 0);
            assert!(!state.is_hand_over_by_folds());
        }
    }
}

#[test]
fn table_recreated_after_disconnect_starts_with_fresh_bankrolls_and_dealer() {
    let handler = HoldemGameHandler::default();
    let mut room = RoomService::default();
    join_two_player_table(&handler, &mut room, 1);
    handler.handle_start(&mut room, 1);
    let old_state = handler.state("room").unwrap();
    let current = old_state.lock().unwrap().current_position;
    handler.handle_play(
        &mut room,
        current as u64 + 1,
        serde_json::to_value(request(TexasHoldEmAction::FOLD, 0)).unwrap(),
    );
    {
        let old = old_state.lock().unwrap();
        assert_eq!(old.phase, TexasHoldEmPhase::Settlement);
        assert!(old.chips.values().any(|&chips| chips != 1000));
    }
    room.disconnect(2);
    room.disconnect(1);
    assert!(!room.room_exists("room"));

    join_two_player_table(&handler, &mut room, 3);
    handler.handle_start(&mut room, 3);
    let new_state = handler.state("room").unwrap();
    assert!(!Arc::ptr_eq(&old_state, &new_state));
    let new = new_state.lock().unwrap();
    assert_eq!(new.dealer_position, 0);
    assert_eq!(new.starting_chips, HashMap::from([(0, 1000), (1, 1000)]));
}

#[test]
fn reused_room_name_does_not_carry_the_old_lobby_auto_strategy() {
    let handler = HoldemGameHandler::default();
    let mut room = RoomService::default();
    join_two_player_table(&handler, &mut room, 1);
    let configured = handler.handle_auto_strategy(
        &mut room,
        1,
        serde_json::to_value(WsTexasHoldEmAutoStrategyRequest {
            strategy: TexasHoldEmAutoStrategy::CHECK_CALL,
        })
        .unwrap(),
    );
    assert!(matches!(
        &configured.messages[0].payload,
        OutboundPayload::Response(ws_common::RequestResponse::WithoutData(response))
            if matches!(response.code, share_type_public::WsResponseCode::OK)
    ));
    room.disconnect(2);
    room.disconnect(1);
    assert!(!room.room_exists("room"));

    join_two_player_table(&handler, &mut room, 3);
    handler.handle_start(&mut room, 3);
    let state = handler.state("room").unwrap();
    {
        let mut game = state.lock().unwrap();
        assert_eq!(game.current_position, 0);
        assert!(game.call_amount(0) > 0);
        game.set_turn_countdown(0);
    }
    let mut dispatch = Dispatch::default();
    handler.auto_tick(&mut room, "room", &state, &mut dispatch);
    assert!(state.lock().unwrap().folded.contains(&0));
}

#[tokio::test]
async fn background_task_prunes_retired_table_data_without_an_active_hand() {
    let mut handler = HoldemGameHandler::default();
    let mut room = RoomService::default();
    join_two_player_table(&handler, &mut room, 1);
    let retired = room.room_identity("room").unwrap();
    handler.prepare_table_for_start(&room, "room", 1000);
    handler.handle_auto_strategy(
        &mut room,
        1,
        serde_json::to_value(WsTexasHoldEmAutoStrategyRequest {
            strategy: TexasHoldEmAutoStrategy::CHECK_CALL,
        })
        .unwrap(),
    );
    assert!(handler.table_states.lock().unwrap().contains_key(&retired));
    assert!(
        handler
            .auto_strategies
            .lock()
            .unwrap()
            .contains_key(&retired)
    );
    room.disconnect(2);
    room.disconnect(1);
    assert!(!retired.is_live());

    join_two_player_table(&handler, &mut room, 3);
    let live = room.room_identity("room").unwrap();
    handler.prepare_table_for_start(&room, "room", 1000);
    let service = Arc::new(tokio::sync::Mutex::new(room));
    let senders = Arc::new(tokio::sync::Mutex::new(HashMap::new()));
    handler.set_context(senders, service);
    tokio::time::timeout(Duration::from_secs(2), async {
        while handler.table_states.lock().unwrap().contains_key(&retired)
            || handler
                .auto_strategies
                .lock()
                .unwrap()
                .contains_key(&retired)
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("tick drops retired table data");
    assert!(handler.table_states.lock().unwrap().contains_key(&live));
}

#[test]
fn invalid_raise_leaves_the_live_hand_and_turn_unchanged() {
    let handler = HoldemGameHandler::default();
    let mut room = RoomService::default();
    join_two_player_table(&handler, &mut room, 1);
    handler.handle_start(&mut room, 1);
    let active = handler.state("room").expect("started holdem state");
    let (session, stack, call, minimum) = {
        let state = active.lock().unwrap();
        let position = state.current_position;
        let session = state.base.lock().unwrap().players[&position].0;
        (
            session,
            state.chip_count(position),
            state.call_amount(position),
            state.min_raise,
        )
    };
    assert!(call > 0 && stack - call >= minimum);
    let snapshot = || {
        let state = active.lock().unwrap();
        (
            state.current_position,
            state.phase,
            state.turn_countdown(),
            state.current_bet,
            state.pot,
            state.chips.clone(),
            state.round_bets.clone(),
            state.contributions.clone(),
            state.acted.clone(),
            state.all_in.clone(),
        )
    };
    let before = snapshot();
    for amount in [stack - call + 1, i32::MAX] {
        let dispatch = handler.handle_play(
            &mut room,
            session,
            serde_json::json!({
                "action": TexasHoldEmAction::RAISE,
                "amount": amount,
            }),
        );
        assert_eq!(dispatch.messages.len(), 1);
        let response = &dispatch.messages[0];
        assert_eq!(response.recipient, session);
        assert!(matches!(
            &response.payload,
            OutboundPayload::Response(ws_common::RequestResponse::WithoutData(response))
                if response.route == Routes::PLAY as i32
                    && matches!(response.code, share_type_public::WsResponseCode::NO_PERMISSION)
        ));
        assert_eq!(snapshot(), before);
    }
    let dispatch = handler.handle_play(
        &mut room,
        session,
        serde_json::json!({
            "action": TexasHoldEmAction::RAISE,
            "amount": stack - call,
        }),
    );
    assert!(dispatch.messages.iter().any(|message| matches!(
        &message.payload,
        OutboundPayload::Event(event) if event.code == WsCode::PLAY as i32
    )));
    assert_eq!(
        before.5.values().sum::<i32>() + before.4,
        snapshot().5.values().sum::<i32>() + snapshot().4
    );
}

#[test]
fn bet_or_raise_must_be_funded_but_explicit_short_all_in_is_legal() {
    for (action, existing, stack) in [
        (TexasHoldEmAction::BET, 0, 5),
        (TexasHoldEmAction::RAISE, 10, 15),
    ] {
        let mut state = new_state();
        state.current_bet = existing;
        state.min_raise = 10;
        state.chips.insert(0, stack);
        assert!(apply_action(&mut state, 0, request(action, 10)).is_none());
        assert_eq!(state.chip_count(0), stack);
        assert_eq!(state.current_bet, existing);
        assert_eq!(state.pot, 0);
        assert!(state.acted.is_empty() && state.all_in.is_empty());

        let event = apply_action(&mut state, 0, request(TexasHoldEmAction::ALL_IN, 0)).unwrap();
        assert!(event.all_in);
        assert_eq!(event.amount, stack);
        assert_eq!(state.current_bet, stack);
    }
}

#[test]
fn room_handlers_reject_malformed_plays_and_a_table_below_minimum_size() {
    let handler = HoldemGameHandler::default();
    let mut room = RoomService::default();
    let _ = room.handle_common_request(1, &join_request("owner"), GameId::TEXAS_HOLD_EM, || {
        handler.build_room_settings()
    });

    assert_eq!(
        handler
            .handle_play(&mut room, 1, serde_json::json!(null))
            .messages
            .len(),
        1
    );
    assert_eq!(handler.handle_start(&mut room, 1).messages.len(), 1);
}

#[test]
fn replaced_current_hand_player_is_folded_by_automatic_control() {
    let handler = HoldemGameHandler::default();
    let mut room = RoomService::default();
    for (session_id, name) in [(1, "owner"), (2, "guest")] {
        let _ = room.handle_common_request(
            session_id,
            &join_request(name),
            GameId::TEXAS_HOLD_EM,
            || handler.build_room_settings(),
        );
    }
    let _ = handler.handle_start(&mut room, 1);
    let state = handler.state("room").expect("started holdem state");
    let (position, session_id) = {
        let locked = state.lock().expect("holdem state lock");
        let position = locked.current_position;
        let session_id = locked.base.lock().expect("common state lock").players[&position].0;
        (position, session_id)
    };
    let _ = room.disconnect(session_id);
    let _ = room.handle_common_request(
        3,
        &join_request("replacement"),
        GameId::TEXAS_HOLD_EM,
        || handler.build_room_settings(),
    );

    let mut dispatch = Dispatch::default();
    handler.auto_tick(&mut room, "room", &state, &mut dispatch);
    assert!(
        state
            .lock()
            .expect("holdem state lock")
            .folded
            .contains(&position)
    );
}

#[test]
fn handler_exposes_supported_games_and_rejects_unknown_game_routes() {
    let mut handler = HoldemGameHandler::default();
    assert!(handler.accepts_game_id(GameId::OMAHA_HOLD_EM));
    assert!(!handler.accepts_game_id(GameId::TRACTOR));
    assert!(handler.supports_ai_players());
    assert_eq!(handler.game_id(), GameId::TEXAS_HOLD_EM);
    assert!(handler.build_game_state().can_accept_players());

    let dispatch = handler.handle_game_request(
        &mut RoomService::default(),
        1,
        ClientRequest {
            route: -999,
            data: serde_json::Value::Null,
        },
    );
    assert_eq!(dispatch.messages.len(), 1);
}

#[tokio::test]
async fn dropping_the_handler_releases_background_runtime_resources() {
    let mut handler = HoldemGameHandler::default();
    let senders = Arc::new(tokio::sync::Mutex::new(HashMap::new()));
    let room_service = Arc::new(tokio::sync::Mutex::new(RoomService::default()));

    handler.set_context(Arc::clone(&senders), Arc::clone(&room_service));
    drop(handler);

    tokio::time::timeout(Duration::from_secs(1), async {
        while Arc::strong_count(&senders) > 1 || Arc::strong_count(&room_service) > 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("retired handler must release its runtime resources");
}

#[tokio::test]
async fn background_turn_is_queued_before_the_next_room_request_can_commit() {
    let mut handler = HoldemGameHandler::default();
    let mut room = RoomService::default();
    for session in 1..=2 {
        room.handle_common_request(
            session,
            &join_request(&format!("p{session}")),
            handler.game_id(),
            || handler.build_room_settings(),
        );
    }
    handler.handle_start(&mut room, 1);
    let state = handler.state("room").expect("active hand");
    let before = state.lock().unwrap().turn_countdown();
    let room = Arc::new(tokio::sync::Mutex::new(room));
    let (sender, mut frames, _) = session_sender_channel(8);
    let senders = Arc::new(tokio::sync::Mutex::new(HashMap::from([(1, sender)])));
    let blocked = senders.lock().await;
    handler.set_context(Arc::clone(&senders), Arc::clone(&room));

    tokio::time::timeout(Duration::from_secs(2), async {
        while state.lock().unwrap().turn_countdown() == before {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("background tick advances the countdown");
    let state_unlocked = state.try_lock().is_ok();
    let room_held = room.try_lock().is_err();
    drop(blocked);

    let frame = tokio::time::timeout(Duration::from_secs(2), frames.recv())
        .await
        .expect("background turn arrives")
        .expect("client receives a frame");
    let event: serde_json::Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
    assert_eq!(event["code"], WsCode::CHANGE_DEAL as i32);
    assert_eq!(event["data"]["turn_countdown"], before - 1);
    assert!(state_unlocked, "hand lock must be released before sending");
    assert!(
        room_held,
        "turn update and enqueue must be ordered together"
    );
}

fn start_named_table(
    handler: &HoldemGameHandler,
    room: &mut RoomService,
    key: &str,
    first: u64,
) -> crate::game_state::HoldemStateHandle {
    for (offset, name) in ["owner", "guest"].into_iter().enumerate() {
        let mut request = join_request(name);
        request.data["password"] = serde_json::json!(key);
        room.handle_common_request(first + offset as u64, &request, handler.game_id(), || {
            handler.build_room_settings()
        });
    }
    handler.handle_start(room, first);
    handler.state(key).expect("active hand")
}

fn poison_table_lock<T>(lock: &Mutex<T>) {
    let result = std::panic::catch_unwind(|| {
        let _guard = lock.lock().unwrap();
        panic!("injected poker table failure");
    });
    assert!(result.is_err());
    assert!(lock.is_poisoned());
}

#[tokio::test]
async fn background_failure_closes_only_the_broken_table() {
    for poison_common in [false, true] {
        let mut handler = HoldemGameHandler::default();
        let mut room = RoomService::default();
        let broken = start_named_table(&handler, &mut room, "broken", 1);
        let healthy = start_named_table(&handler, &mut room, "healthy", 11);
        let broken_common = room.room_common_state("broken").unwrap();
        let before = healthy.lock().unwrap().turn_countdown();
        if poison_common {
            poison_table_lock(&broken_common);
        } else {
            poison_table_lock(&broken);
        }

        let service = Arc::new(tokio::sync::Mutex::new(room));
        let (broken_sender, mut broken_frames, _) = session_sender_channel(8);
        let (healthy_sender, mut healthy_frames, _) = session_sender_channel(8);
        let senders = Arc::new(tokio::sync::Mutex::new(HashMap::from([
            (1, broken_sender),
            (11, healthy_sender),
        ])));
        handler.set_context(senders, Arc::clone(&service));

        let retired = tokio::time::timeout(Duration::from_secs(2), broken_frames.recv())
            .await
            .expect("broken table receives disband")
            .expect("broken player's transport remains available");
        let retired: serde_json::Value = serde_json::from_str(retired.to_text().unwrap()).unwrap();
        assert_eq!(retired["code"], WsCode::DISBAND as i32);
        for remaining in [before - 1, before - 2] {
            let turn = tokio::time::timeout(Duration::from_secs(2), healthy_frames.recv())
                .await
                .expect("healthy table continues to receive ticks")
                .unwrap();
            let turn: serde_json::Value = serde_json::from_str(turn.to_text().unwrap()).unwrap();
            assert_eq!(turn["code"], WsCode::CHANGE_DEAL as i32);
            assert_eq!(turn["data"]["turn_countdown"], remaining);
        }
        let room = service.lock().await;
        assert!(!room.room_exists("broken"));
        assert_eq!(room.room_key_of(1), None);
        assert_eq!(room.room_key_of(2), None);
        assert!(room.room_exists("healthy"));
        assert!(handler.state("broken").is_none());
        assert_eq!(broken_common.is_poisoned(), poison_common);
        assert_eq!(broken.is_poisoned(), !poison_common);
    }
}

#[tokio::test]
async fn a_stale_poisoned_hand_does_not_close_the_current_room() {
    for recreate in [false, true] {
        let mut handler = HoldemGameHandler::default();
        let mut room = RoomService::default();
        let broken = start_named_table(&handler, &mut room, "room", 1);
        let host = if recreate {
            room.disconnect(2);
            room.disconnect(1);
            assert!(!room.room_exists("room"));
            join_two_player_table(&handler, &mut room, 3);
            3
        } else {
            room.reset_room_common_state_for_new_game("room").unwrap();
            1
        };
        poison_table_lock(&broken);
        let identity = room.room_identity("room").unwrap();
        let common = room.room_common_state("room").unwrap();

        let (sender, mut frames, _) = session_sender_channel(8);
        let senders = Arc::new(tokio::sync::Mutex::new(HashMap::from([(host, sender)])));
        let service = Arc::new(tokio::sync::Mutex::new(room));
        handler.set_context(senders, Arc::clone(&service));
        tokio::time::timeout(Duration::from_secs(2), async {
            while handler.state("room").is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("old hand has been removed from the registry");
        let room = service.lock().await;
        assert_eq!(room.room_identity("room"), Some(identity));
        assert!(Arc::ptr_eq(
            &room.room_common_state("room").unwrap(),
            &common
        ));
        assert_eq!(room.room_key_of(host).as_deref(), Some("room"));
        assert!(frames.try_recv().is_err());
    }
}

#[test]
fn quitting_a_healthy_table_still_succeeds_when_a_different_table_is_poisoned() {
    let mut handler = HoldemGameHandler::default();
    let mut room = RoomService::default();
    let broken = start_named_table(&handler, &mut room, "broken", 1);
    start_named_table(&handler, &mut room, "healthy", 11);
    poison_table_lock(&broken);
    let request = ClientRequest {
        route: Routes::QUIT as i32,
        data: serde_json::json!({}),
    };
    let mut dispatch = room
        .handle_common_request(12, &request, handler.game_id(), || {
            handler.build_room_settings()
        })
        .unwrap();
    handler.after_common_request(&mut room, 12, &request, &mut dispatch);

    assert!(dispatch.messages.iter().any(|message| {
        message.recipient == 12
            && matches!(&message.payload, OutboundPayload::Response(
                ws_common::RequestResponse::WithoutData(response)
            ) if matches!(response.code, share_type_public::WsResponseCode::OK))
    }));
    assert!(dispatch.messages.iter().any(|message| {
        message.recipient == 1
            && matches!(&message.payload, OutboundPayload::Event(event)
                if event.code == WsCode::DISBAND as i32)
    }));
    assert!(!room.room_exists("broken"));
    assert!(room.room_exists("healthy"));
    assert_eq!(room.room_key_of(11).as_deref(), Some("healthy"));
    assert_eq!(room.room_key_of(12), None);
    assert!(handler.state("healthy").is_none());
}

#[test]
fn table_snapshots_ignore_sessions_that_are_not_in_the_room() {
    let handler = HoldemGameHandler::default();
    let state = Arc::new(Mutex::new(new_state()));
    let mut dispatch = Dispatch::default();

    handler.push_table_snapshot(&RoomService::default(), 99, &state, &mut dispatch);
    assert!(dispatch.messages.is_empty());
}

#[test]
fn smallest_deck_limits_bots_and_players_and_larger_decks_restore_seats() {
    for variant in crate::poker_variant::POKER_VARIANTS {
        let handler = HoldemGameHandler::default();
        let mut room = RoomService::with_ai_players_enabled(true);
        let join = |room: &mut RoomService, id| {
            let mut request = join_request(&format!("p{id}"));
            request.data["game_id"] = serde_json::json!(variant.game_id);
            room.handle_common_request(id, &request, variant.game_id, || handler.build_room_settings());
        };
        let change = |room: &mut RoomService, removed| {
            room.update_room_settings(
                1,
                &share_type_public::WsSettingPayload {
                    current_configs: HashMap::from([("removed_ranks".to_owned(), removed)]),
                },
            )
        };
        join(&mut room, 1);
        assert!(change(&mut room, 9).is_err());
        change(&mut room, 8).unwrap();
        room.handle_common_request(
            1,
            &ClientRequest {
                route: Routes::ADD_AI as i32,
                data: serde_json::json!({"count": 8}),
            },
            variant.game_id,
            || handler.build_room_settings(),
        );
        let capacity = 12 / variant.hole_cards;
        assert_eq!(room.room_members("room").len(), capacity);
        join(&mut room, 2);
        assert_eq!(room.session_position(2), None);
        change(&mut room, 0).unwrap();
        join(&mut room, 2);
        assert_eq!(room.session_position(2), Some(capacity));
        assert!(change(&mut room, 8).is_err());
        assert_eq!(room.room_configs("room").unwrap()["removed_ranks"], 0);
        change(&mut room, 7).unwrap();
        handler.handle_start(&mut room, 1);
        let state = handler.state("room").unwrap();
        let state = state.lock().unwrap();
        assert_eq!(state.min_rank, 9);
        assert_eq!(state.hands.len(), capacity + 1);
        assert!(state.deck.len() >= 8);
    }
}
