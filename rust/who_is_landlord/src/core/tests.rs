use super::*;
use rand::{SeedableRng, rngs::StdRng};
fn room() -> Room {
    Room::new(
        "room".into(),
        ["A".into(), "B".into(), "C".into()],
        &mut StdRng::seed_from_u64(42),
    )
}
#[test]
fn every_player_receives_eighteen_cards_and_play_starts_with_private_roles() {
    let mut seen_leaders = std::collections::BTreeSet::new();
    for seed in 0..128 {
        let mut room = Room::new(
            "room".into(),
            ["A".into(), "B".into(), "C".into()],
            &mut StdRng::seed_from_u64(seed),
        );
        let landlord = room.landlord_position;
        let leader = room.current_position;
        seen_leaders.insert((landlord, leader));
        assert_eq!(room.phase, WhoIsLandlordPhase::PLAY);
        let deck = room
            .players
            .iter()
            .flat_map(|p| p.hand.iter().copied())
            .collect::<Vec<_>>();
        assert_eq!(deck.len(), 54);
        assert_eq!(
            deck.into_iter().collect::<std::collections::BTreeSet<_>>(),
            (1..=54).collect()
        );
        for position in 0..3 {
            let state = room.state_for(position);
            assert_eq!(state.hand.len(), 18);
            assert_eq!(state.current_position, leader as i32);
            assert_eq!(
                state.landlord_position,
                (position == landlord).then_some(landlord as i32)
            );
            assert!(state.players.iter().all(|p| p.card_count == 18));
            for player in state.players {
                assert_eq!(
                    player.role,
                    if player.position != position as i32 {
                        WhoIsLandlordRole::UNKNOWN
                    } else if position == landlord {
                        WhoIsLandlordRole::LANDLORD
                    } else {
                        WhoIsLandlordRole::FARMER
                    }
                );
            }
            let wire = serde_json::to_value(room.state_for(position)).unwrap();
            assert!(wire.get("bottom_cards").is_none());
        }
        let card = room.players[leader].hand[0];
        assert!(!room.apply(
            (leader + 1) % 3,
            WhoIsLandlordAction::Play { cards: vec![card] }
        ));
        assert!(room.apply(leader, WhoIsLandlordAction::Play { cards: vec![card] }));
        assert_eq!(room.players[leader].hand.len(), 17);
        assert_eq!(room.current_position, (leader + 1) % 3);
    }
    assert_eq!(
        seen_leaders.len(),
        9,
        "the first player must remain independent of the hidden role"
    );
}

#[test]
fn removed_bury_action_and_phase_are_rejected_by_the_protocol() {
    assert!(
        serde_json::from_value::<WhoIsLandlordAction>(
            serde_json::json!({"type":"Bury","data":{"cards":[1,2,3]}})
        )
        .is_err()
    );
    assert!(serde_json::from_value::<WhoIsLandlordPhase>(serde_json::json!(1)).is_err());
}
#[test]
fn full_takeover_finishes_and_settlement_is_zero_sum() {
    let mut room = room();
    for player in &mut room.players {
        player.away = true;
    }
    let mut steps = 0;
    while room.automatic_step() {
        steps += 1;
        assert!(steps <= 216);
    }
    assert_eq!(room.phase, WhoIsLandlordPhase::SETTLEMENT);
    assert_eq!(room.scores.iter().sum::<i32>(), 0);
    assert!(
        room.state_for(0)
            .players
            .iter()
            .all(|p| p.role != WhoIsLandlordRole::UNKNOWN)
    );
}

#[test]
fn automatic_results_are_validated_and_applied_at_most_once() {
    let mut room = room();
    let position = room.current_position;
    room.players[position].away = true;
    let turn = room.prepare_automatic_turn().unwrap();
    let missing = (1..=54).find(|card| !turn.hand.contains(card)).unwrap();
    for action in [
        WhoIsLandlordAction::Pass,
        WhoIsLandlordAction::SetAuto { intelligent: true },
        WhoIsLandlordAction::Play {
            cards: vec![missing],
        },
        WhoIsLandlordAction::Play {
            cards: vec![turn.hand[0], turn.hand[0]],
        },
    ] {
        assert!(!room.apply_automatic_action(&turn, action));
        assert!(room.is_current_automatic_turn(&turn));
        assert_eq!(room.players[position].hand, turn.hand);
    }
    let action = turn.basic_action();
    assert!(room.apply_automatic_action(&turn, action.clone()));
    assert!(!room.apply_automatic_action(&turn, action));
    assert_eq!(room.players[position].hand.len(), 17);
}

#[test]
fn returning_to_the_same_presence_still_invalidates_the_old_turn() {
    let mut room = room();
    let position = room.current_position;
    let mut common = ws_common::CommonGameState::new();
    for seat in 0..3 {
        common
            .players
            .insert(seat, (seat as u64 + 1, format!("p{seat}")));
    }
    common.away_positions.insert(position);
    room.sync_presence(&common);
    let turn = room.prepare_automatic_turn().unwrap();
    common.away_positions.remove(&position);
    room.sync_presence(&common);
    common.away_positions.insert(position);
    room.sync_presence(&common);
    let current = room.prepare_automatic_turn().unwrap();
    assert_eq!(current.hand, turn.hand);
    assert_eq!(current.position, turn.position);
    assert_ne!(current.revision, turn.revision);
    assert!(!room.is_current_automatic_turn(&turn));
}

#[cfg(feature = "official")]
#[test]
fn member_takeover_uses_ai_by_default_and_respects_an_explicit_opt_out() {
    let mut room = room();
    let p = room.current_position;
    let mut common = ws_common::CommonGameState::new();
    for seat in 0..3 {
        common
            .players
            .insert(seat, (seat as u64 + 1, format!("p{seat}")));
    }
    common.set_member_position(p, true);
    room.sync_presence(&common);
    assert!(room.state_for(p).auto_intelligent);
    assert!(!room.state_for((p + 1) % 3).auto_intelligent);
    assert!(room.prepare_automatic_turn().is_none());

    common.mark_away(p);
    common.mark_ai_takeover_position(p);
    room.sync_presence(&common);
    let smart = room.prepare_automatic_turn().unwrap();
    assert!(smart.intelligent);
    assert!(room.apply(p, WhoIsLandlordAction::SetAuto { intelligent: false }));
    room.sync_presence(&common);
    assert!(!room.is_current_automatic_turn(&smart));
    assert!(!room.prepare_automatic_turn().unwrap().intelligent);

    common.set_member_position(p, false);
    assert!(room.apply(p, WhoIsLandlordAction::SetAuto { intelligent: true }));
    room.sync_presence(&common);
    assert!(!room.prepare_automatic_turn().unwrap().intelligent);
}

#[cfg(feature = "official")]
#[test]
fn full_intelligent_takeover_finishes_with_eighteen_card_rules() {
    for seed in 0..4 {
        let mut room = Room::new(
            "smart".into(),
            ["A".into(), "B".into(), "C".into()],
            &mut StdRng::seed_from_u64(seed),
        );
        let mut common = ws_common::CommonGameState::new();
        for seat in 0..3 {
            common
                .players
                .insert(seat, (seat as u64 + 1, format!("p{seat}")));
            common.set_member_position(seat, true);
            common.mark_disconnected(seat);
            common.mark_ai_takeover_position(seat);
            assert_eq!(room.players[seat].hand.len(), 18);
        }
        room.sync_presence(&common);
        assert!(room.players.iter().all(|player| player.intelligent));
        let mut steps = 0;
        while room.automatic_step() {
            steps += 1;
            assert!(steps <= 216);
        }
        assert_eq!(room.phase, WhoIsLandlordPhase::SETTLEMENT);
        assert_eq!(room.scores.iter().sum::<i32>(), 0);
    }
}
#[test]
fn bombs_and_rockets_double_scores_for_both_sides() {
    for (cards, winner, scores) in [
        (vec![1, 14, 27, 40], 0, [4, -2, -2]),
        (vec![53, 54], 1, [-4, 2, 2]),
    ] {
        let mut room = room();
        room.phase = WhoIsLandlordPhase::PLAY;
        room.landlord_position = 0;
        room.current_position = winner;
        room.players[winner].hand = cards.clone();
        assert!(room.apply(winner, WhoIsLandlordAction::Play { cards }));
        assert_eq!(room.phase, WhoIsLandlordPhase::SETTLEMENT);
        assert_eq!(room.scores, scores);
    }
}
#[test]
fn pass_twice_returns_lead_and_invalid_turn_does_not_mutate() {
    let mut room = room();
    room.phase = WhoIsLandlordPhase::PLAY;
    room.current_position = 0;
    room.players[0].hand = vec![1, 2];
    assert!(!room.apply(1, WhoIsLandlordAction::Pass));
    assert!(!room.apply(0, WhoIsLandlordAction::Pass));
    assert!(room.apply(0, WhoIsLandlordAction::Play { cards: vec![1] }));
    assert!(room.apply(1, WhoIsLandlordAction::Pass));
    assert!(room.apply(2, WhoIsLandlordAction::Pass));
    assert_eq!(room.current_position, 0);
    assert!(room.last_play.is_none());
}

fn assert_rejected_play_preserves_room(room: &mut Room, position: usize, cards: Vec<i32>) {
    let states = (0..3)
        .map(|seat| serde_json::to_value(room.state_for(seat)).unwrap())
        .collect::<Vec<_>>();
    let revision = room.revision;
    let passes = room.consecutive_passes;
    #[cfg(feature = "official")]
    let history = room.history.clone();
    assert!(!room.apply(position, WhoIsLandlordAction::Play { cards }));
    for (seat, state) in states.into_iter().enumerate() {
        assert_eq!(serde_json::to_value(room.state_for(seat)).unwrap(), state);
    }
    assert_eq!(room.revision, revision);
    assert_eq!(room.consecutive_passes, passes);
    #[cfg(feature = "official")]
    assert_eq!(room.history, history);
}

#[test]
fn malformed_play_is_rejected_instead_of_becoming_a_different_legal_move() {
    let mut room = room();
    let position = room.current_position;
    let card = room.players[position].hand[0];
    for cards in [
        vec![card, card],
        vec![card, 0],
        vec![card, -1],
        vec![card, 55],
        vec![card, i32::MIN],
        vec![card, i32::MAX],
        vec![card; 19],
        vec![card; 4096],
        Vec::new(),
    ] {
        assert_rejected_play_preserves_room(&mut room, position, cards);
    }
    assert!(room.apply(position, WhoIsLandlordAction::Play { cards: vec![card] }));
    assert_eq!(room.players[position].hand.len(), 17);
}

#[test]
fn malformed_bomb_cannot_raise_the_multiplier_or_finish_the_hand() {
    let mut room = room();
    room.landlord_position = 0;
    room.current_position = 0;
    let bomb = vec![1, 14, 27, 40];
    room.players[0].hand = bomb.clone();
    for extra in [0, 55, 1] {
        let mut cards = bomb.clone();
        cards.push(extra);
        assert_rejected_play_preserves_room(&mut room, 0, cards);
    }
    assert!(room.apply(
        0,
        WhoIsLandlordAction::Play {
            cards: vec![40, 27, 14, 1]
        }
    ));
    assert_eq!(room.phase, WhoIsLandlordPhase::SETTLEMENT);
    assert_eq!(room.scores, [4, -2, -2]);
}

#[test]
fn malformed_response_does_not_reset_the_pass_sequence() {
    let mut room = room();
    room.current_position = 0;
    let lead = room.players[0].hand[0];
    assert!(room.apply(0, WhoIsLandlordAction::Play { cards: vec![lead] }));
    assert!(room.apply(1, WhoIsLandlordAction::Pass));
    let card = room.players[2]
        .hand
        .iter()
        .copied()
        .max_by_key(|card| card_rank(*card))
        .unwrap();
    assert_rejected_play_preserves_room(&mut room, 2, vec![card, card]);
    assert!(room.apply(2, WhoIsLandlordAction::Pass));
    assert_eq!(room.current_position, 0);
    assert!(room.last_play.is_none());
}

#[test]
fn an_unordered_eighteen_card_plane_remains_a_legal_whole_hand_finish() {
    let mut room = room();
    room.current_position = 0;
    let mut cards = (1..=6)
        .flat_map(|card| [card, card + 13, card + 26])
        .collect::<Vec<_>>();
    cards.reverse();
    assert_eq!(cards.len(), 18);
    room.players[0].hand = cards.clone();
    assert!(room.apply(0, WhoIsLandlordAction::Play { cards }));
    assert_eq!(room.phase, WhoIsLandlordPhase::SETTLEMENT);
    assert!(room.players[0].hand.is_empty());
    assert_eq!(room.scores.iter().sum::<i32>(), 0);
}
#[test]
/// 验证 AI 会用更大的顺子压制而不是错误过牌。
fn brain_plays_a_higher_straight_instead_of_passing() {
    let mut round = room();
    let room = &mut round;
    room.phase = WhoIsLandlordPhase::PLAY;
    room.current_position = 1;
    room.players[1].away = true;
    room.players[1].hand = vec![15, 16, 17, 18, 19];
    room.last_play = Some(Play {
        position: 0,
        cards: vec![1, 2, 3, 4, 5],
        combo: classify(&[1, 2, 3, 4, 5]).unwrap(),
    });

    let WhoIsLandlordAction::Play { cards } = brain_action(
        &room.players[1].hand,
        &room.last_play.as_ref().unwrap().cards,
    ) else {
        panic!("brain should answer a beatable straight");
    };
    let combo = classify(&cards).expect("legal brain cards");
    assert_eq!(combo.kind, ComboKind::Straight);
    assert!(can_beat(combo, room.last_play.as_ref().unwrap().combo));
}
