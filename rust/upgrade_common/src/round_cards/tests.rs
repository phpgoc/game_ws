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
