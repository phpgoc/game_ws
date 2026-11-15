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

    let BrainAction::Play(cards) = brain_action(room, 1) else {
        panic!("brain should answer a beatable straight");
    };
    let combo = classify(&cards).expect("legal brain cards");
    assert_eq!(combo.kind, ComboKind::Straight);
    assert!(can_beat(combo, room.last_play.as_ref().unwrap().combo));
}
