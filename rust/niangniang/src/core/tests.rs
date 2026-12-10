use super::*;
use rand::{SeedableRng, rngs::StdRng};
#[cfg(feature = "official")]
mod ai;
mod rank_groups;
fn room(decks: i32) -> Room {
    Room::new(
        "test".into(),
        (0..4).map(|p| format!("p{p}")),
        decks,
        &mut StdRng::seed_from_u64(7),
    )
}
fn fixture(hands: [Vec<i32>; 4]) -> Room {
    let mut r = room(2);
    r.level = 9;
    for (p, cards) in hands.into_iter().enumerate() {
        r.players[p].hand = cards;
    }
    r
}
fn play(r: &mut Room, p: usize, cards: &[i32]) -> bool {
    r.apply(
        p,
        NiangniangAction::Play {
            cards: cards.to_vec(),
        },
    )
}
#[test]
fn deals_all_cards_with_unique_physical_ids_and_private_views() {
    for decks in MIN_DECK_COUNT..=MAX_DECK_COUNT {
        let r = room(decks);
        let cards = r
            .players
            .iter()
            .flat_map(|p| p.hand.iter().copied())
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(cards, (1..=54 * decks).collect());
        let mut counts: Vec<_> = r.players.iter().map(|p| p.hand.len()).collect();
        counts.sort();
        assert_eq!(
            counts,
            match decks {
                1 => vec![13, 13, 14, 14],
                2 => vec![27; 4],
                3 => vec![40, 40, 41, 41],
                _ => unreachable!(),
            }
        );
        for p in 0..4 {
            let state = r.state_for(p);
            assert_eq!(state.hand, r.players[p].hand);
            let json = serde_json::to_value(state).unwrap();
            assert!(
                json["players"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|v| v.get("hand").is_none())
            );
        }
    }
}
#[test]
fn equal_count_single_rank_no_bombs_and_invalid_moves_are_atomic() {
    let mut r = fixture([
        vec![1, 14, 27, 40, 55, 68, 2],
        vec![13, 26, 39, 52, 67, 3],
        vec![4],
        vec![5],
    ]);
    assert!(!play(&mut r, 1, &[13]));
    assert!(!play(&mut r, 0, &[1, 2]));
    assert!(!play(&mut r, 0, &[1, 1]));
    assert!(!play(&mut r, 0, &[109]));
    assert!(!r.apply(0, NiangniangAction::Pass));
    assert_eq!(r.players[0].hand.len(), 7);
    assert!(play(&mut r, 0, &[1, 14, 27, 40, 55, 68]));
    let before = r.players[1].hand.clone();
    assert!(!play(&mut r, 1, &[13, 26, 39, 52, 67])); // 五张 2 压不了六张 3
    assert_eq!(r.players[1].hand, before);
}
#[test]
fn level_below_jokers_above_two_and_same_rank_never_beats_itself() {
    assert!(strength(1, 3) > strength(13, 3));
    assert!(strength(53, 3) > strength(1, 3));
    assert!(strength(54, 3) > strength(53, 3));
    assert_eq!(strength(55, 3), strength(1, 3));
    let mut r = fixture([vec![1, 2], vec![14, 3], vec![4], vec![5]]);
    assert!(play(&mut r, 0, &[1]));
    assert!(!play(&mut r, 1, &[14]));
}
#[test]
fn finished_leader_partner_takes_over_after_all_pass_and_finished_seats_are_skipped() {
    let mut r = fixture([vec![1], vec![2, 3], vec![4, 5], vec![6, 7]]);
    assert!(play(&mut r, 0, &[1]));
    for p in 1..=3 {
        assert!(r.apply(p, NiangniangAction::Pass));
    }
    assert_eq!(r.current, 2);
    assert!(r.last.is_none());
    assert!(play(&mut r, 2, &[4]));
    assert!(r.apply(3, NiangniangAction::Pass));
    assert_eq!(r.current, 1);
}
#[test]
fn beating_a_finished_player_keeps_the_new_winners_lead() {
    let mut r = fixture([vec![1], vec![2, 3], vec![4, 5], vec![6, 7]]);
    assert!(play(&mut r, 0, &[1]));
    assert!(play(&mut r, 1, &[2]));
    for p in [2, 3] {
        assert!(r.apply(p, NiangniangAction::Pass));
    }
    assert_eq!(r.current, 1);
    assert!(r.last.is_none());
}
#[test]
fn all_placements_dealer_changes_levels_and_tributes() {
    for dealer in 0..4 {
        for dealer_won in [true, false] {
            for (place, count) in [(2, 2), (3, 1), (4, 0)] {
                let mut r = room(1);
                r.dealer = dealer;
                r.levels = [6, 8];
                r.level = r.levels[dealer % 2];
                let first = if dealer_won { dealer } else { (dealer + 1) % 4 };
                let partner = (first + 2) % 4;
                let other = (first + 1) % 4;
                let other2 = (first + 3) % 4;
                r.finished = match place {
                    2 => vec![first, partner],
                    3 => vec![first, other, partner],
                    _ => vec![first, other, other2],
                };
                r.finish_round();
                let result = r.result.clone().unwrap();
                assert_eq!(result.advanced, if dealer_won { count } else { 0 });
                assert_eq!(result.tribute_count, count);
                assert_eq!(
                    result.next_dealer_position,
                    ((dealer + if dealer_won { 2 } else { 1 }) % 4) as i32
                );
                assert_eq!(
                    r.levels[first % 2],
                    if dealer_won {
                        (if first % 2 == 0 { 6 } else { 8 }) + count
                    } else {
                        if first % 2 == 0 { 6 } else { 8 }
                    }
                );
                let sizes: Vec<_> = r.players.iter().map(|p| p.hand.len()).collect();
                assert!(r.next_round(&mut StdRng::seed_from_u64(99)));
                assert_eq!(r.tributes.len(), count as usize);
                for t in &r.tributes {
                    assert_eq!((t.to_position + 3) % 4, t.from_position);
                    assert!(
                        r.players[t.to_position as usize]
                            .hand
                            .contains(&t.tribute_card)
                    );
                    assert!(
                        r.players[t.from_position as usize]
                            .hand
                            .contains(&t.return_card)
                    );
                    assert!(
                        r.players[t.to_position as usize]
                            .hand
                            .iter()
                            .filter(|c| **c != t.tribute_card)
                            .all(|c| strength(*c, r.level) >= strength(t.return_card, r.level))
                    );
                    assert!(
                        r.players[t.from_position as usize]
                            .hand
                            .iter()
                            .filter(|c| **c != t.return_card)
                            .all(|c| strength(*c, r.level) <= strength(t.tribute_card, r.level))
                    );
                }
                let cards: std::collections::BTreeSet<_> =
                    r.players.iter().flat_map(|p| p.hand.clone()).collect();
                assert_eq!(cards, (1..=54).collect());
                assert_eq!(
                    r.players.iter().map(|p| p.hand.len()).sum::<usize>(),
                    sizes.iter().sum::<usize>()
                );
            }
        }
    }
}
#[test]
fn must_play_and_win_at_ace_and_non_dealer_can_never_clear_ace() {
    let mut r = room(1);
    r.level = 13;
    r.levels = [13, 14];
    r.finished = vec![0, 2];
    r.finish_round();
    assert_eq!(r.levels, [14, 14]);
    assert_eq!(r.phase, NiangniangPhase::ROUND_OVER);
    r.level = 14;
    r.finished = vec![0, 1, 3];
    r.finish_round();
    assert_eq!(r.phase, NiangniangPhase::ROUND_OVER);
    assert_eq!(r.winner, None);
    r.finished = vec![1, 3];
    r.finish_round();
    assert_eq!(r.phase, NiangniangPhase::ROUND_OVER);
    assert_eq!(r.levels, [14, 14]);
    r.finished = vec![0, 1, 2];
    r.finish_round();
    assert_eq!(r.phase, NiangniangPhase::MATCH_OVER);
    assert_eq!(r.winner, Some(0));
    assert!(!r.next_round(&mut StdRng::seed_from_u64(1)));
}
#[test]
fn normal_auto_always_covers_but_ai_yields_to_partner() {
    let mut r = fixture([vec![1, 3], vec![4, 5], vec![6, 7], vec![8, 9]]);
    assert!(play(&mut r, 0, &[1]));
    assert!(r.apply(1, NiangniangAction::Pass));
    assert!(matches!(r.choose(2, false), NiangniangAction::Play { .. }));
    assert_eq!(r.choose(2, true), NiangniangAction::Pass);
}
#[test]
fn complete_seeded_matches_terminate_without_losing_cards_or_illegal_actions() {
    for decks in 1..=2 {
        for seed in 0..6 {
            let mut rng = StdRng::seed_from_u64(seed);
            let mut r = Room::new(
                "sim".into(),
                (0..4).map(|p| format!("{p}")),
                decks,
                &mut rng,
            );
            let mut moves = 0;
            while r.phase != NiangniangPhase::MATCH_OVER && moves < 30000 {
                if r.phase == NiangniangPhase::ROUND_OVER {
                    assert!(r.next_round(&mut rng));
                } else {
                    let p = r.current;
                    let action = r.choose(p, seed % 2 == 0);
                    let before = r.players.iter().map(|p| p.hand.len()).sum::<usize>();
                    let played = match &action {
                        NiangniangAction::Play { cards } => cards.len(),
                        _ => 0,
                    };
                    assert!(r.apply_turn(p, action));
                    assert_eq!(
                        r.players.iter().map(|p| p.hand.len()).sum::<usize>(),
                        before - played
                    );
                }
                moves += 1;
            }
            assert_eq!(
                r.phase,
                NiangniangPhase::MATCH_OVER,
                "seed={seed}, decks={decks}"
            );
        }
    }
}

#[test]
fn six_player_deals_are_even_and_cover_all_physical_cards() {
    for decks in MIN_DECK_COUNT..=MAX_DECK_COUNT {
        let r = six_player_room(decks);
        for p in 0..6 {
            assert_eq!(r.state_for(p).players.len(), 6);
            assert_eq!(r.state_for(p).hand.len(), (9 * decks) as usize);
        }
        let mut cards: Vec<_> = r.players.iter().flat_map(|p| p.hand.clone()).collect();
        cards.sort_unstable();
        assert_eq!(cards, (1..=54 * decks).collect::<Vec<_>>());
    }
}

fn six_player_room(decks: i32) -> Room {
    Room::new(
        "six".into(),
        (0..6).map(|p| format!("p{p}")),
        decks,
        &mut StdRng::seed_from_u64(7),
    )
}

#[test]
fn six_player_placements_only_count_effective_places_or_a_top_three_sweep() {
    for (order, expected_at, count) in [
        ([0, 2, 4, 1, 3, 5], 3, 3),
        ([0, 2, 1, 4, 3, 5], 3, 2),
        ([0, 1, 2, 3, 4, 5], 5, 1),
        ([0, 1, 3, 2, 4, 5], 5, 1),
        ([0, 1, 2, 4, 3, 5], 5, 0),
        ([0, 1, 4, 2, 3, 5], 5, 0),
    ] {
        for rotation in 0..6 {
            let order = order.map(|p| (p + rotation) % 6);
            for dealer_won in [false, true] {
                let mut r = six_player_room(1);
                r.dealer = (rotation + usize::from(!dealer_won)) % 6;
                r.level = 11;
                r.levels = [11, 11];
                for previous in 0..expected_at {
                    r.finished = order[..previous].to_vec();
                    assert!(!r.finish_round(), "{order:?}");
                    assert!(r.result.is_none());
                }
                r.finished = order[..expected_at].to_vec();
                assert!(r.finish_round());
                let result = r.result.as_ref().unwrap();
                assert_eq!(result.winning_team, (rotation % 2) as i32);
                assert_eq!(result.dealer_won, dealer_won);
                assert_eq!(result.tribute_count, count);
                assert_eq!(result.advanced, if dealer_won { count } else { 0 });
                assert_eq!(
                    result.finish_order.len(),
                    if expected_at == 5 { 6 } else { 3 }
                );
                if expected_at == 5 {
                    assert_eq!(result.finish_order[5], order[5] as i32);
                }
                let next = (r.dealer + if dealer_won { 2 } else { 1 }) % 6;
                assert_eq!(result.next_dealer_position, next as i32);
                assert!(r.next_round(&mut StdRng::seed_from_u64(8)));
                assert_eq!(r.tributes.len(), count as usize);
                for (i, t) in r.tributes.iter().enumerate() {
                    let to = (next + 2 * i) % 6;
                    let from = (to + 5) % 6;
                    assert_eq!((t.from_position, t.to_position), (from as i32, to as i32));
                    assert!(r.players[to].hand.contains(&t.tribute_card));
                    assert!(r.players[from].hand.contains(&t.return_card));
                }
            }
        }
    }
}

#[test]
fn six_player_dealer_must_win_with_tribute_while_playing_ace() {
    let mut r = six_player_room(2);
    r.level = 13;
    r.levels = [13, 14];
    r.finished = vec![0, 2, 4];
    assert!(r.finish_round());
    assert_eq!(r.levels, [14, 14]);
    assert_eq!(r.phase, NiangniangPhase::ROUND_OVER);
    r.level = 14;
    r.finished = vec![1, 3, 5];
    assert!(r.finish_round());
    assert_eq!(r.phase, NiangniangPhase::ROUND_OVER);
    r.finished = vec![0, 1, 2, 4, 3];
    assert!(r.finish_round());
    assert_eq!(r.phase, NiangniangPhase::ROUND_OVER);
    r.finished = vec![0, 2, 4];
    assert!(r.finish_round());
    assert_eq!(r.phase, NiangniangPhase::MATCH_OVER);
    assert_eq!(r.winner, Some(0));
}

#[test]
fn six_player_turn_wraps_and_finished_leader_hands_off_to_next_active_teammate() {
    let mut r = six_player_room(1);
    r.level = 9;
    for (player, hand) in r.players.iter_mut().zip([
        vec![1],
        vec![2, 8],
        vec![],
        vec![4, 10],
        vec![5, 11],
        vec![6, 12],
    ]) {
        player.hand = hand;
    }
    // First out is the opposing team, so the round continues through the fifth place.
    r.finished = vec![1, 2];
    r.players[1].hand.clear();
    assert!(play(&mut r, 0, &[1]));
    for position in [3, 4, 5] {
        assert!(r.apply(position, NiangniangAction::Pass));
    }
    assert_eq!(r.current, 4);
    assert!(r.last.is_none());
    assert!(play(&mut r, 4, &[5]));
    assert_eq!(r.current, 5);
    assert!(r.apply(5, NiangniangAction::Pass));
    assert_eq!(r.current, 3);
}
