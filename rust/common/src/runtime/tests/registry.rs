use super::*;
use share_type_public::GameId;

struct Handler {
    primary: GameId,
    games: Vec<GameId>,
}

impl GameHandler for Handler {
    fn game_id(&self) -> GameId {
        self.primary
    }

    fn game_ids(&self) -> Vec<GameId> {
        self.games.clone()
    }

    fn build_game_state(&self) -> Box<dyn crate::GameState> {
        Box::new(crate::SharedGameState::new())
    }

    fn build_room_settings(&self) -> SettingsBuilderResult {
        (crate::GameSettings::new(1, 4), HashMap::new())
    }

    fn handle_game_request(
        &mut self,
        _: &mut RoomService,
        _: SessionId,
        _: ClientRequest,
    ) -> Dispatch {
        panic!("registry tests must not dispatch game requests")
    }
}

#[test]
fn variants_share_a_handler_and_other_games_have_separate_rooms() {
    let mut registry = GameRegistry::new();
    let poker = Handler {
        primary: GameId::TEXAS_HOLD_EM,
        games: vec![GameId::TEXAS_HOLD_EM, GameId::OMAHA_HOLD_EM],
    };
    assert!(poker.accepts_game_id(GameId::OMAHA_HOLD_EM));
    assert!(!poker.accepts_game_id(GameId::TRACTOR));
    registry.register(poker).unwrap();
    registry
        .register(Handler {
            primary: GameId::TRACTOR,
            games: vec![GameId::TRACTOR],
        })
        .unwrap();

    let texas = registry.slot_for_game_id(GameId::TEXAS_HOLD_EM).unwrap();
    let omaha = registry.slot_for_game_id(GameId::OMAHA_HOLD_EM).unwrap();
    let tractor = registry.slot_for_game_id(GameId::TRACTOR).unwrap();
    assert!(Arc::ptr_eq(&texas, &omaha));
    assert!(!Arc::ptr_eq(&texas.room_service, &tractor.room_service));
    assert!(registry.slot_for_game_id(GameId::LANDLORD).is_none());
    assert_eq!(registry.slots.len(), 2);
    assert_eq!(registry.slots_by_game_id.len(), 3);
}

#[test]
fn conflicting_registration_is_atomic_and_keeps_existing_handler() {
    let mut registry = GameRegistry::new();
    registry
        .register(Handler {
            primary: GameId::OMAHA_HOLD_EM,
            games: vec![GameId::OMAHA_HOLD_EM],
        })
        .unwrap();
    let original = registry.slot_for_game_id(GameId::OMAHA_HOLD_EM).unwrap();
    let error = registry
        .register(Handler {
            primary: GameId::TEXAS_HOLD_EM,
            games: vec![GameId::TEXAS_HOLD_EM, GameId::OMAHA_HOLD_EM],
        })
        .unwrap_err();
    assert!(error.to_string().contains("already registered"));
    assert!(registry.slot_for_game_id(GameId::TEXAS_HOLD_EM).is_none());
    assert!(Arc::ptr_eq(
        &original,
        &registry.slot_for_game_id(GameId::OMAHA_HOLD_EM).unwrap()
    ));
    assert_eq!(registry.slots.len(), 1);
}

#[test]
fn invalid_declarations_leave_registry_unchanged() {
    for (games, expected) in [
        (vec![], "declares no GameId"),
        (
            vec![GameId::TEXAS_HOLD_EM, GameId::TEXAS_HOLD_EM],
            "declared more than once",
        ),
        (vec![GameId::OMAHA_HOLD_EM], "declare its primary GameId"),
    ] {
        let mut registry = GameRegistry::new();
        let error = registry
            .register(Handler {
                primary: GameId::TEXAS_HOLD_EM,
                games,
            })
            .unwrap_err();
        assert!(error.to_string().contains(expected), "{error}");
        assert!(registry.slots.is_empty());
        assert!(registry.slots_by_game_id.is_empty());
    }
}
