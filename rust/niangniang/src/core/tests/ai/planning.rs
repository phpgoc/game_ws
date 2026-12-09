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
