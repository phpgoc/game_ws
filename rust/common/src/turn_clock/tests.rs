use super::*;

#[test]
fn pause_freezes_time_and_other_seats_cannot_extend_a_turn() {
    let mut room = CommonGameState::new();
    room.add_player(0, 1, "a");
    room.add_player(1, 2, "b");
    let mut clock = HumanTurnClock::default();
    let start = Instant::now();
    clock.sync(&room, Some(0), start);
    room.pause();
    clock.sync(&room, Some(0), start + Duration::from_secs(28));
    assert_eq!(clock.expired_seat(), None);
    room.resume();
    clock.sync(&room, Some(0), start + Duration::from_secs(100));
    room.mark_away(1);
    clock.sync(&room, Some(0), start + Duration::from_secs(101));
    assert_eq!(clock.expired_seat(), None);
    clock.sync(&room, Some(0), start + Duration::from_secs(102));
    assert_eq!(clock.expired_seat(), Some(0));
    room.mark_away(0);
    room.clear_away_position(0);
    clock.sync(&room, Some(0), start + Duration::from_secs(103));
    assert_eq!(clock.expired_seat(), None);
    clock.sync(&room, Some(0), start + Duration::from_secs(132));
    assert_eq!(clock.expired_seat(), None);
    clock.sync(&room, Some(0), start + Duration::from_secs(133));
    assert_eq!(clock.expired_seat(), Some(0));
    clock.sync(&room, None, start + Duration::from_secs(134));
    assert_eq!(clock.expired_seat(), None);
}
