use super::*;

fn residual_room<const N: usize>(ranks: [&[i32]; N], me: usize) -> Room {
    let mut room = Room::new(
        "planning".into(),
        (0..N).map(|p| format!("p{p}")),
        1,
        &mut StdRng::seed_from_u64(7),
    );
    let mut remaining = (1..=54).collect::<Vec<_>>();
    for (player, ranks) in room.players.iter_mut().zip(ranks) {
        player.hand.clear();
        for &wanted in ranks {
            let index = remaining.iter().position(|&id| rank(id) == wanted).unwrap();
            player.hand.push(remaining.remove(index));
        }
    }
    room.history = remaining
        .into_iter()
        .map(|id| PublicTurn::Play {
            position: 0,
            cards: vec![id],
        })
        .collect();
    room.finished = (0..N)
        .filter(|&seat| room.players[seat].hand.is_empty())
        .collect();
    room.current = me;
    room.level = 7;
    room.levels = [7, 7];
    room.last = None;
    room.passed.clear();
    room.tributes.clear();
    room
}

#[test]
fn split_feed_enters_the_official_policy_and_the_referee_records_the_first_finisher() {
    let mut r = residual_room([&[8, 8, 14, 14, 14], &[3, 4], &[13], &[11]], 0);
    r.tributes.push(NiangniangTribute {
        from_position: 3,
        to_position: 2,
        tribute_card: r.players[2].hand[0],
        return_card: r.players[3].hand[0],
    });
    let action = r.choose(0, true);
    assert_eq!(normalized(action.clone()), Some((8, 1)));
    assert!(r.apply_turn(0, action));
    assert!(r.apply_turn(1, NiangniangAction::Pass));
    let king = r.players[2].hand.clone();
    assert!(r.apply_turn(2, NiangniangAction::Play { cards: king }));
    assert_eq!(r.finished, [2]);
    assert_eq!(r.current, 3);
}

fn finished_owner(r: &mut Room, owner: usize, wanted: i32, passed: &[usize]) {
    let card = r
        .history
        .iter()
        .find_map(|turn| match turn {
            PublicTurn::Play { cards, .. } if rank(cards[0]) == wanted => Some(cards[0]),
            _ => None,
        })
        .unwrap();
    r.last = Some((owner, vec![card]));
    r.passed = passed.to_vec();
}

#[test]
fn takes_the_lead_before_an_enemy_receives_the_wind_and_finishes() {
    let mut r = residual_room([&[3, 5], &[4], &[13, 8, 8], &[]], 2);
    finished_owner(&mut r, 3, 6, &[0, 1]);
    let mut passing = residual_room([&[3, 5], &[4], &[13, 8, 8], &[]], 2);
    finished_owner(&mut passing, 3, 6, &[0, 1]);
    assert!(passing.apply_turn(2, NiangniangAction::Pass));
    assert_eq!(passing.current, 1);
    let last = passing.players[1].hand.clone();
    assert!(passing.apply_turn(1, NiangniangAction::Play { cards: last }));
    assert_eq!(passing.result.unwrap().tribute_count, 2);

    let action = r.choose(2, true);
    assert_eq!(normalized(action.clone()), Some((13, 1)));
    assert!(r.apply_turn(2, action));
    assert!(r.passed.is_empty());
    assert!(r.apply_turn(0, NiangniangAction::Pass));
    assert!(r.apply_turn(1, NiangniangAction::Pass));
    assert_eq!(r.current, 2);
    assert!(r.last.is_none());
    let pair = r.choose(2, true);
    assert_eq!(normalized(pair.clone()), Some((8, 2)));
    assert!(r.apply_turn(2, pair));
    assert_eq!(r.finished, [3, 2]);
}

#[test]
fn lets_the_wind_skip_a_finished_teammate_in_six_player_play() {
    let mut r = residual_room([&[3, 5], &[], &[4, 6], &[13], &[3, 4], &[14, 8, 8]], 5);
    finished_owner(&mut r, 1, 9, &[2, 3, 4]);
    assert_eq!(r.choose(5, true), NiangniangAction::Pass);
    assert!(r.apply_turn(5, NiangniangAction::Pass));
    assert!(r.apply_turn(0, NiangniangAction::Pass));
    assert_eq!(r.current, 3);
    let king = r.players[3].hand.clone();
    assert!(r.apply_turn(3, NiangniangAction::Play { cards: king }));
    assert_eq!(r.finished, [1, 3]);
}

#[test]
fn covering_reopens_the_response_for_an_enemy_who_already_passed() {
    let mut r = residual_room([&[3, 5], &[14], &[13, 8, 8], &[]], 2);
    finished_owner(&mut r, 3, 6, &[0, 1]);
    // 单张 A 的归属公开；过牌仍不能作为它没有 A 的证据。
    r.tributes.push(NiangniangTribute {
        from_position: 0,
        to_position: 1,
        tribute_card: r.players[1].hand[0],
        return_card: r.players[0].hand[0],
    });
    assert_eq!(normalized(r.choose(2, true)), Some((13, 1)));
    let king = r.players[2]
        .hand
        .iter()
        .copied()
        .find(|&id| rank(id) == 13)
        .unwrap();
    assert!(r.apply_turn(2, NiangniangAction::Play { cards: vec![king] }));
    assert!(r.passed.is_empty());
    assert!(r.apply_turn(0, NiangniangAction::Pass));
    let ace = r.players[1].hand.clone();
    assert!(r.apply_turn(1, NiangniangAction::Play { cards: ace }));
    assert_eq!(r.result.unwrap().tribute_count, 2);
}

#[test]
fn wind_skips_the_next_finished_teammate_before_reaching_the_last_short_hand() {
    let mut r = residual_room([&[13, 8, 8], &[], &[3, 5], &[], &[4, 6], &[9]], 0);
    finished_owner(&mut r, 1, 6, &[2, 4, 5]);
    assert_eq!(
        next_seat(6, 0, 1, seat_mask(&r.finished), seat_mask(&[0, 2, 4, 5])),
        (5, true)
    );
    let action = r.choose(0, true);
    assert_eq!(normalized(action.clone()), Some((13, 1)));
    assert!(r.apply_turn(0, action));
    assert!(r.passed.is_empty());
}

#[test]
fn six_player_fourth_place_can_be_conceded_to_guarantee_the_allied_fifth() {
    let mut r = residual_room([&[], &[], &[13, 8, 8], &[], &[3, 4], &[9]], 2);
    r.finished = vec![0, 1, 3];
    r.level = 14;
    r.levels = [14, 7];
    finished_owner(&mut r, 3, 6, &[4, 5]);
    // 让 5 位第四后，剩下的 2、4 都是本队，第五名必属本队。
    assert_eq!(r.choose(2, true), NiangniangAction::Pass);
    assert!(r.apply_turn(2, NiangniangAction::Pass));
    assert_eq!(r.current, 5);
    let last = r.players[5].hand.clone();
    assert!(r.apply_turn(5, NiangniangAction::Play { cards: last }));
    assert!(
        r.result.is_none(),
        "第四名尚不能直接结算六人分队头两名的局面"
    );
    assert_eq!(r.current, 2);
    assert!(r.apply_turn(2, NiangniangAction::Pass));
    assert!(r.apply_turn(4, NiangniangAction::Pass));
    assert!(r.last.is_none());
    let pair = r.choose(2, true);
    assert_eq!(normalized(pair.clone()), Some((8, 2)));
    assert!(r.apply_turn(2, pair));
    assert!(r.apply_turn(4, NiangniangAction::Pass));
    let king = r.choose(2, true);
    assert!(r.apply_turn(2, king));
    assert_eq!(r.result.as_ref().unwrap().tribute_count, 1);
    assert_eq!(r.winner, Some(0));
}

#[test]
fn four_player_second_place_records_two_tributes_and_only_the_dealer_passes_a() {
    for dealer in [0, 1] {
        let mut r = residual_room([&[], &[3, 4], &[8, 8], &[5]], 2);
        r.level = 14;
        r.dealer = dealer;
        let action = r.choose(2, true);
        assert_eq!(normalized(action.clone()), Some((8, 2)));
        assert!(r.apply_turn(2, action));
        let result = r.result.as_ref().unwrap();
        assert_eq!(result.tribute_count, 2);
        assert_eq!(result.dealer_won, dealer == 0);
        assert_eq!(r.winner, (dealer == 0).then_some(0));
    }
}

#[test]
fn six_player_third_teammate_finishes_to_lock_three_tributes() {
    let mut r = residual_room([&[], &[3, 4], &[], &[5, 6], &[8, 8], &[9]], 4);
    let action = r.choose(4, true);
    assert_eq!(normalized(action.clone()), Some((8, 2)));
    assert!(r.apply_turn(4, action));
    let result = r.result.unwrap();
    assert_eq!(result.finish_order, [0, 2, 4]);
    assert_eq!(result.tribute_count, 3);
}
