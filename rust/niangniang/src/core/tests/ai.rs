#[path = "../../../../../../ai/niangniang/src/embedded/tests/paired_evaluation.rs"]
mod paired_evaluation;

use super::*;
use crate::ai_input::PublicTurn;
use std::collections::BTreeMap;

mod planning;

#[test]
fn public_ledger_is_atomic_survives_takeover_and_does_not_read_enemy_hands() {
    let mut r = room(2);
    for step in 0..100 {
        if r.phase != NiangniangPhase::PLAY {
            break;
        }
        let p = r.current;
        let observation = r.ai_observation(p);
        let before = crate::ai::choose(&observation).expect("valid public ledger at every turn");
        assert_eq!(before, r.choose(p, true));
        let a = (p + 1) % 4;
        let b = (p + 3) % 4;
        if !r.players[a].hand.is_empty() && !r.players[b].hand.is_empty() {
            let card = r.players[a].hand[0];
            r.players[a].hand[0] = r.players[b].hand[0];
            r.players[b].hand[0] = card;
            assert_eq!(
                before,
                r.choose(p, true),
                "hidden ownership cannot affect AI"
            );
            let card = r.players[a].hand[0];
            r.players[a].hand[0] = r.players[b].hand[0];
            r.players[b].hand[0] = card;
        }
        let history = r.history.clone();
        for viewer in 0..4 {
            let _ = r.state_for(viewer);
        }
        let card = r.players[p].hand[0];
        assert!(!r.apply_turn(
            p,
            NiangniangAction::Play {
                cards: vec![card, card]
            }
        ));
        assert_eq!(history, r.history);
        // 中途才开智能模式，仍使用开局就累计的公共记录。
        let action = if step < 20 {
            r.choose(p, false)
        } else {
            before
        };
        assert!(r.apply_turn(p, action.clone()));
        assert_eq!(r.history.len(), history.len() + 1);
        match action {
            NiangniangAction::Play { cards } => assert_eq!(
                r.history.last(),
                Some(&PublicTurn::Play { position: p, cards })
            ),
            NiangniangAction::Pass => {
                assert_eq!(r.history.last(), Some(&PublicTurn::Pass { position: p }))
            }
            _ => unreachable!(),
        }
    }
}

fn normalized(action: NiangniangAction) -> Option<(i32, usize)> {
    match action {
        NiangniangAction::Play { cards } => Some((rank(cards[0]), cards.len())),
        NiangniangAction::Pass => None,
        _ => unreachable!(),
    }
}

#[test]
fn public_strategy_is_invariant_to_seat_rotation_and_equivalent_suits() {
    let mut r = room(2);
    for _ in 0..100 {
        if r.phase != NiangniangPhase::PLAY {
            break;
        }
        let p = r.current;
        let expected = normalized(r.choose(p, true));
        for offset in 1..4 {
            let rotate = |p: i32| (p + offset) % 4;
            let mut state = r.state_for(p);
            state.self_position = rotate(state.self_position);
            state.current_position = rotate(state.current_position);
            state.dealer_position = rotate(state.dealer_position);
            if offset % 2 == 1 {
                state.team_levels.swap(0, 1);
            }
            for player in &mut state.players {
                player.position = rotate(player.position);
            }
            state.last_play_position = state.last_play_position.map(rotate);
            for position in &mut state.passed_positions {
                *position = rotate(*position);
            }
            for position in &mut state.finish_order {
                *position = rotate(*position);
            }
            for tribute in &mut state.tributes {
                tribute.from_position = rotate(tribute.from_position);
                tribute.to_position = rotate(tribute.to_position);
            }
            let history = r
                .history
                .iter()
                .map(|turn| match turn {
                    PublicTurn::Play { position, cards } => PublicTurn::Play {
                        position: rotate(*position as i32) as usize,
                        cards: cards.clone(),
                    },
                    PublicTurn::Pass { position } => PublicTurn::Pass {
                        position: rotate(*position as i32) as usize,
                    },
                })
                .collect::<Vec<_>>();
            assert_eq!(
                expected,
                normalized(
                    crate::ai::choose(&crate::ai_input::AiObservation {
                        state,
                        history: &history
                    })
                    .unwrap()
                )
            );
        }
        let suit = |card: i32| {
            let base = (card - 1) / 54 * 54;
            let index = (card - 1) % 54;
            if index >= 52 {
                card
            } else {
                base + (index + 13) % 52 + 1
            }
        };
        let mut state = r.state_for(p);
        for card in &mut state.hand {
            *card = suit(*card);
        }
        for card in &mut state.last_play_cards {
            *card = suit(*card);
        }
        for tribute in &mut state.tributes {
            tribute.tribute_card = suit(tribute.tribute_card);
            tribute.return_card = suit(tribute.return_card);
        }
        let history = r
            .history
            .iter()
            .map(|turn| match turn {
                PublicTurn::Play { position, cards } => PublicTurn::Play {
                    position: *position,
                    cards: cards.iter().copied().map(suit).collect(),
                },
                turn => turn.clone(),
            })
            .collect::<Vec<_>>();
        assert_eq!(
            expected,
            normalized(
                crate::ai::choose(&crate::ai_input::AiObservation {
                    state,
                    history: &history
                })
                .unwrap()
            )
        );
        assert!(r.apply_turn(p, r.choose(p, true)));
    }
}

#[test]
fn automatic_dispatch_keeps_normal_covering_and_uses_intelligent_policy() {
    let mut r = room(2);
    for step in 0..100 {
        if r.phase != NiangniangPhase::PLAY {
            break;
        }
        let p = r.current;
        let intelligent = step % 2 == 1;
        let expected = if intelligent {
            crate::ai::choose(&r.ai_observation(p)).unwrap()
        } else {
            let action = r.choose(p, false);
            if let Some((_, previous)) = &r.last {
                let mut counts = BTreeMap::<i32, usize>::new();
                for card in &r.players[p].hand {
                    *counts.entry(strength(*card, r.level)).or_default() += 1;
                }
                let minimum = counts.iter().find(|(rank, count)| {
                    **rank > strength(previous[0], r.level) && **count >= previous.len()
                });
                match (&action, minimum) {
                    (NiangniangAction::Play { cards }, Some((minimum, _))) => {
                        assert_eq!(strength(cards[0], r.level), *minimum);
                        assert_eq!(cards.len(), previous.len());
                    }
                    (NiangniangAction::Pass, None) => (),
                    _ => panic!("normal automation must cover whenever legal"),
                }
            }
            action
        };
        r.players[p].away = true;
        r.players[p].intelligent = intelligent;
        assert!(r.automatic_step());
        let expected = match expected {
            NiangniangAction::Play { cards } => PublicTurn::Play { position: p, cards },
            NiangniangAction::Pass => PublicTurn::Pass { position: p },
            _ => unreachable!(),
        };
        assert_eq!(r.history.last(), Some(&expected));
        r.players[p].away = false;
        r.players[p].intelligent = false;
    }
}

#[test]
fn member_takeover_uses_ai_by_default_and_respects_an_explicit_opt_out() {
    let mut room = room(2);
    let p = room.current;
    let mut common = ws_common::CommonGameState::new();
    for seat in 0..room.player_count() {
        common
            .players
            .insert(seat, (seat as u64 + 1, format!("p{seat}")));
    }
    common.set_member_position(p, true);
    room.sync_presence(&common);
    assert!(room.state_for(p).auto_intelligent);
    assert!(!room.state_for((p + 1) % 4).auto_intelligent);
    assert!(room.prepare_automatic_turn().is_none());

    common.mark_disconnected(p);
    common.mark_ai_takeover_position(p);
    room.sync_presence(&common);
    let smart = room.prepare_automatic_turn().unwrap();
    assert!(room.players[p].intelligent);
    assert!(room.apply(p, NiangniangAction::SetAuto { intelligent: false }));
    room.sync_presence(&common);
    assert!(!room.is_current_automatic_turn(smart.token));
    assert!(!room.players[p].intelligent);
    assert_eq!(
        room.prepare_automatic_turn().unwrap().calculate(),
        room.choose(p, false)
    );

    common.set_member_position(p, false);
    assert!(room.apply(p, NiangniangAction::SetAuto { intelligent: true }));
    room.sync_presence(&common);
    assert!(!room.players[p].intelligent);
}

#[test]
fn full_matches_keep_public_inventory_valid_through_tributes_and_reset() {
    for count in [DEFAULT_PLAYER_COUNT, MAX_PLAYER_COUNT] {
        for decks in 1..=2 {
            for seed in 800..806 {
                let mut rng = StdRng::seed_from_u64(seed);
                let mut r = Room::new(
                    "full-ai".into(),
                    (0..count).map(|p| format!("p{p}")),
                    decks,
                    &mut rng,
                );
                let mut common = ws_common::CommonGameState::new();
                for p in 0..count {
                    common.players.insert(p, (p as u64 + 1, format!("p{p}")));
                    common.set_member_position(p, true);
                    common.mark_away(p);
                    common.mark_ai_takeover_position(p);
                }
                r.sync_presence(&common);
                assert!(r.players.iter().all(|player| player.intelligent));
                let mut actions = 0;
                let mut rounds_with_tribute = 0;
                while r.phase != NiangniangPhase::MATCH_OVER {
                    assert!(
                        actions < 30000,
                        "match failed to terminate: {count}, {decks}, {seed}"
                    );
                    if r.phase == NiangniangPhase::ROUND_OVER {
                        assert!(r.next_round(&mut rng));
                        assert!(r.history.is_empty());
                        rounds_with_tribute += usize::from(!r.tributes.is_empty());
                    } else {
                        let expected = crate::ai::choose(&r.ai_observation(r.current))
                            .expect("valid public inventory at each turn");
                        let turn = r.prepare_automatic_turn().unwrap();
                        let calculated = turn.calculate();
                        assert_eq!(calculated, expected);
                        assert!(turn.accepts(&calculated));
                        assert!(r.apply_automatic_action(turn.token, calculated));
                        actions += 1;
                    }
                }
                assert!(rounds_with_tribute > 0);
            }
        }
    }
}
