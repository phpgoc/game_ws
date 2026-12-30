use super::*;
use crate::{Rank, card_is_trump};

fn group(card: Card) -> Option<Suit> {
    (!card_is_trump(card, Rank::Three, Some(Suit::Heart)))
        .then(|| card.suit())
        .flatten()
}

fn id_group(id: i32) -> Option<Suit> {
    group(Card::try_from(id).unwrap())
}

#[test]
fn public_round_ledger_bounds_follow_obligations_and_fixed_copies() {
    let deck = [
        1, 4, 5, 7, 8, 9, 104, 105, 107, 108, 204, 304, 404, 504, 14, 27, 40, 26, 28, 19,
    ];
    let mut round = RoundCards::new(deck, [Some(4); 4]);
    round.reveal(1, &[4, 104, 204, 304, 404]);
    round.reveal(2, &[26]);
    round.reveal(3, &[105]);
    round.finish_bury(1, [Some(4); 4]);
    assert_eq!(round.exposed_cards(1).count(), 0);
    round.record_play(0, &[7, 107], Some(&[7, 107, 5]), None, id_group);
    round.record_play(
        1,
        &[8, 9],
        None,
        Some((Some(Suit::Spade), 2, true)),
        id_group,
    );
    round.record_play(
        2,
        &[108, 27],
        None,
        Some((Some(Suit::Spade), 2, true)),
        id_group,
    );
    assert!(round.is_void(2, Some(Suit::Spade)));
    assert!(round.showed_trump_on_short_follow(2));
    assert_eq!(round.exposed_cards(0).collect::<Vec<_>>(), [5]);

    let view = round.view(2, &[26, 40], None, 4).unwrap();
    let stock = view.seat(1, group).unwrap();
    let score = |card: Card| group(card) == Some(Suit::Spade) && card.points() > 0;
    assert_eq!(stock.multiplicity(1, score).max, 1);
    assert_eq!(stock.multiplicity(2, |_| true).max, 0);
    // 六副的五分张中，即使外面剩得多，同一席也不能突破公开跟牌上界。
    assert_eq!(stock.copies(Card::try_from(4).unwrap()).max, 1);
    let pair = [Card::try_from(5).unwrap(), Card::try_from(105).unwrap()];
    assert!(!view.seat(0, group).unwrap().may_hold(&pair));
    assert!(!view.seat(3, group).unwrap().may_hold(&pair));
    let stock = round
        .view(3, &[105, 4, 28, 19], None, 4)
        .unwrap()
        .seat(2, group)
        .unwrap();
    assert_eq!(
        stock.matching(|card| group(card) == Some(Suit::Spade)).max,
        0
    );
    assert_eq!(stock.matching(|card| group(card).is_none()).min, 2);
    assert!(
        [1, 14, 27, 40]
            .into_iter()
            .all(|card| id_group(card).is_none())
    );
}

#[test]
fn a_short_pair_follow_can_leave_the_third_copy_but_no_more_pairs() {
    let deck = (0..3).flat_map(|copy| (1..=54).map(move |id| id + copy * 100));
    let mut round = RoundCards::new(deck, [Some(39); 4]);
    let spade = Some(Suit::Spade);
    for (seat, cards) in [(1, [3, 103, 4, 5]), (2, [6, 106, 7, 107])] {
        round.record_play_with_structure(
            seat,
            &cards,
            None,
            Some((spade, 4, FollowStructure::Pairs(2))),
            id_group,
        );
    }
    let own = (14..=52).collect::<Vec<_>>();
    let view = round.view(0, &own, None, 6).unwrap();
    let card = |id| Card::try_from(id).unwrap();
    let short = view.seat(1, group).unwrap();
    assert_eq!(short.copies(card(3)).max, 1);
    assert_eq!(short.copies(card(4)).max, 0);
    assert_eq!(short.copies(card(8)).max, 1);
    assert_eq!(short.copies(card(1)).max, 3);
    assert_eq!(view.seat(2, group).unwrap().copies(card(8)).max, 3);
}

#[test]
fn public_round_ledger_uses_constant_memory_and_keeps_old_snapshot() {
    let mut round = std::sync::Arc::new(RoundCards::new([4, 104], [Some(1), Some(1), None, None]));
    let old = round.clone();
    std::sync::Arc::make_mut(&mut round).record_play(0, &[4], None, None, id_group);
    assert_eq!(old.remaining_cards().collect::<Vec<_>>(), [4, 104]);
    assert_eq!(round.remaining_cards().collect::<Vec<_>>(), [104]);
    assert_eq!(old.hand_count(0), Some(1));
    assert_eq!(round.hand_count(0), Some(0));
    println!(
        "round payload: {} bytes, Arc handle: {} bytes",
        std::mem::size_of::<RoundCards>(),
        std::mem::size_of_val(&round)
    );
    assert!(std::mem::size_of::<RoundCards>() <= 640);
}

#[test]
fn public_round_ledger_distinguishes_possible_and_exposed_groups_through_six_decks() {
    for decks in 2..=usize::from(crate::MAX_DECK_COUNT) {
        let deck = (0..decks)
            .flat_map(|copy| (1..=54).map(move |id| id + copy as i32 * 100))
            .collect::<Vec<_>>();
        let bottom_width = deck.len() % 4 + 4;
        let hand_size = (deck.len() - bottom_width) / 4;
        let own = deck
            .iter()
            .copied()
            .filter(|&id| {
                let card = Card::try_from(id).unwrap();
                card.suit().is_some_and(|suit| suit != Suit::Spade)
            })
            .take(hand_size)
            .collect::<Vec<_>>();
        let mut round = RoundCards::new(deck, [Some(hand_size); 4]);
        let target = |card: Card| card.identity() == 7;
        let view = round.view(0, &own, None, bottom_width).unwrap();
        let stock = view.seat(1, group).unwrap();
        for size in 1..=decks {
            assert_eq!(stock.multiplicity(size, target), Bounds { min: 0, max: 1 });
        }
        assert_eq!(stock.multiplicity(decks + 1, target), Bounds::default());

        let exposed = (0..decks - 1)
            .map(|copy| 7 + copy as i32 * 100)
            .collect::<Vec<_>>();
        round.reveal(1, &exposed);
        let view = round.view(0, &own, None, bottom_width).unwrap();
        let stock = view.seat(1, group).unwrap();
        for size in 1..=decks {
            assert_eq!(
                stock.multiplicity(size, target),
                Bounds {
                    min: usize::from(size < decks),
                    max: 1
                },
                "decks={decks}, size={size}"
            );
        }
        let other = view.seat(2, group).unwrap();
        assert_eq!(other.copies(Card::try_from(7).unwrap()).max, 1);
        assert_eq!(other.multiplicity(2, target).max, 0);
    }
}

#[test]
fn public_round_ledger_tightens_each_follow_multiplicity_without_limiting_trumps() {
    for decks in 2..=usize::from(crate::MAX_DECK_COUNT) {
        for followed_copies in 1..decks {
            let deck = (0..decks)
                .flat_map(|copy| (1..=54).map(move |id| id + copy as i32 * 100))
                .collect::<Vec<_>>();
            let bottom_width = deck.len() % 4 + 4;
            let hand_size = (deck.len() - bottom_width) / 4;
            let own = deck
                .iter()
                .copied()
                .filter(|&id| {
                    let card = Card::try_from(id).unwrap();
                    card.suit().is_some_and(|suit| suit != Suit::Spade)
                })
                .take(hand_size - decks)
                .collect::<Vec<_>>();
            let mut round = RoundCards::new(deck, [Some(hand_size); 4]);
            let lead = (0..decks)
                .map(|copy| 13 + copy as i32 * 100)
                .collect::<Vec<_>>();
            let mut follow = (0..followed_copies)
                .map(|copy| 7 + copy as i32 * 100)
                .collect::<Vec<_>>();
            follow.extend([3, 4, 5, 6, 8].into_iter().take(decks - followed_copies));
            round.record_play(0, &lead, None, None, id_group);
            round.record_play(
                1,
                &follow,
                None,
                Some((Some(Suit::Spade), decks, true)),
                id_group,
            );
            let view = round.view(0, &own, None, bottom_width).unwrap();
            let stock = view.seat(1, group).unwrap();
            assert!(!round.is_void(1, Some(Suit::Spade)));
            let unplayed = Card::try_from(9).unwrap();
            assert_eq!(stock.copies(unplayed).max, followed_copies);
            for size in 2..=decks {
                assert_eq!(
                    stock
                        .multiplicity(size, |card| group(card) == Some(Suit::Spade))
                        .max,
                    usize::from(size <= followed_copies),
                    "decks={decks}, followed={followed_copies}, size={size}"
                );
            }
            // 没跟出足量同门组不等于缺主，也不能把别家的组拼给这一席。
            assert_eq!(stock.copies(Card::try_from(54).unwrap()).max, decks);
            let other = view.seat(2, group).unwrap();
            assert_eq!(other.copies(unplayed).max, decks);
        }
    }
}
