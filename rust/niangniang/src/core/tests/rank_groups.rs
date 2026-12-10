use super::super::{legal_play, rank, strength};

fn rank_group(rank: i32, decks: i32) -> Vec<i32> {
    (0..decks)
        .flat_map(|deck| (0..4).map(move |suit| deck * 54 + suit * 13 + rank - 2))
        .collect()
}

#[test]
fn same_rank_groups_ignore_suits_and_decks_for_every_supported_group_size() {
    for decks in 1..=3 {
        let threes = rank_group(3, decks);
        let fives = rank_group(5, decks);
        for count in 1..=threes.len() {
            let previous = &threes[..count];
            let cards = &fives[..count];
            assert!(legal_play(previous, &threes, 9, &[]));
            assert!(legal_play(cards, &fives, 9, previous));
            assert!(!legal_play(previous, &threes, 9, cards));
            if count > 1 {
                assert!(!legal_play(&fives[..count - 1], &fives, 9, previous));
            }
            if count < fives.len() {
                assert!(!legal_play(&fives[..count + 1], &fives, 9, previous));
            }
        }
    }
}

#[test]
fn equal_rank_has_equal_strength_across_suits_and_cannot_cover_itself() {
    for value in 3..=15 {
        let cards = rank_group(value, 3);
        for level in [3, 9, 14] {
            for card in &cards {
                assert_eq!(rank(*card), value);
                assert_eq!(strength(*card, level), strength(cards[0], level));
            }
            assert!(!legal_play(&cards[2..4], &cards, level, &cards[..2]));
        }
    }
}

#[test]
fn mixed_ranks_are_invalid_even_with_the_same_suit_or_matching_card_count() {
    let hand = [1, 3, 14, 16];
    assert!(!legal_play(&[1, 3], &hand, 9, &[]));
    assert!(!legal_play(&[14, 16], &hand, 9, &[1, 14]));
}
